//! gzip for response bodies.
//!
//! The default is our own encoder: a fast LZ77 matcher (one hash-table candidate per position,
//! greedy) followed by a single deflate block whose Huffman codes are fixed for the process lifetime.
//! Nothing per response is spent building code tables:
//!
//! - `own` (default): codes **trained once at startup** on synthetic feed-shaped JSON (no database
//!   data), sent as a dynamic-Huffman block whose tree header is precomputed bytes. Every symbol keeps
//!   a code, so any input still encodes correctly; only the ratio depends on the training.
//! - `own-fixed`: deflate's built-in fixed Huffman codes (no tree header at all).
//! - `libdeflate`: libdeflate level 1, one compressor reused per thread.
//! - `flate2`: the old behaviour (a new flate2 level-6 encoder per response), kept for A/B runs.
//! - `off`: never compress.
//!
//! Select with `GZIP=<mode>`; `GZIP_MIN=<bytes>` sets the smallest body worth compressing.
//! The matcher's hash table is per thread and never cleared between responses: positions are stored
//! with a running `base`, so entries from earlier responses are simply out of range. That is
//! scratch state of the compressor, not data: nothing from one response can appear in another.

use std::{cell::RefCell, io::Write as _, sync::OnceLock};

const HASH_BITS: u32 = 14;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MIN_MATCH: usize = 4;
const MAX_MATCH: usize = 258;
const WINDOW: usize = 32 * 1024;
const NUM_LIT: usize = 286; // literal/length symbols 0..=285 (256 = end of block)
const NUM_DIST: usize = 30;

const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
/// Order in which code-length code lengths are sent (RFC 1951 3.2.7).
const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
/// gzip member header: magic, deflate, no flags, mtime 0, no extra flags, OS = Unix.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];

// ---------------------------------------------------------------------------------------------
// Configuration and the entry point used by http.rs

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Own,
    OwnFixed,
    Libdeflate,
    Flate2,
    Off,
}

struct Config {
    mode: Mode,
    min: usize,
}

static CONFIG: OnceLock<Config> = OnceLock::new();
static TRAINED: OnceLock<CodeTable> = OnceLock::new();
static FIXED: OnceLock<CodeTable> = OnceLock::new();

thread_local! {
    static MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new());
    static LIBDEFLATE: RefCell<libdeflater::Compressor> =
        RefCell::new(libdeflater::Compressor::new(libdeflater::CompressionLvl::new(1).expect("level 1")));
}

/// Read `GZIP` / `GZIP_MIN` and build the code tables. Call once at startup.
pub fn init(mode: &str, min: Option<usize>) -> (Mode, usize) {
    let mode = match mode {
        "" | "own" => Mode::Own,
        "own-fixed" => Mode::OwnFixed,
        "libdeflate" => Mode::Libdeflate,
        "flate2" => Mode::Flate2,
        "off" => Mode::Off,
        other => panic!("GZIP must be own, own-fixed, libdeflate, flate2 or off (got {other:?})"),
    };
    // Default: only bodies of 1 KB and up (in practice: the feed). A post (~300 B) shrinks by ~17%,
    // a like response (~50 B) would *grow* by the 18-byte gzip header/trailer.
    let min = min.unwrap_or(1024);
    TRAINED.get_or_init(|| CodeTable::trained(&training_corpus()));
    FIXED.get_or_init(CodeTable::fixed);
    let _ = CONFIG.set(Config { mode, min });
    (mode, min)
}

/// True when the client accepts gzip and this body is worth compressing.
pub fn wanted(accepts_gzip: bool, body_len: usize) -> bool {
    let cfg = CONFIG.get().expect("gzip::init not called");
    accepts_gzip && cfg.mode != Mode::Off && body_len >= cfg.min
}

/// Append the gzip stream of `input` to `out` (straight into the response buffer: no extra copy).
pub fn compress_into(input: &[u8], out: &mut Vec<u8>) {
    match CONFIG.get().expect("gzip::init not called").mode {
        Mode::Own => MATCHER.with(|m| m.borrow_mut().gzip(TRAINED.get().unwrap(), input, out)),
        Mode::OwnFixed => MATCHER.with(|m| m.borrow_mut().gzip(FIXED.get().unwrap(), input, out)),
        Mode::Libdeflate => LIBDEFLATE.with(|c| {
            let mut c = c.borrow_mut();
            let start = out.len();
            out.resize(start + c.gzip_compress_bound(input.len()), 0);
            let n = c.gzip_compress(input, &mut out[start..]).expect("gzip bound is enough");
            out.truncate(start + n);
        }),
        Mode::Flate2 => {
            let mut enc = flate2::write::GzEncoder::new(out, flate2::Compression::default());
            enc.write_all(input).expect("gzip into a Vec");
            enc.finish().expect("gzip into a Vec");
        }
        Mode::Off => unreachable!("wanted() is false when GZIP=off"),
    }
}

// ---------------------------------------------------------------------------------------------
// Bit writer (deflate packs bits LSB-first)

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline(always)]
    fn put(&mut self, bits: u32, n: u32) {
        self.acc |= (bits as u64) << self.n;
        self.n += n;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    /// Flush every whole byte; returns the leftover partial byte as (bits, count).
    fn flush_bytes(&mut self) -> (u64, u32) {
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
        (self.acc, self.n)
    }

    /// Flush everything, padding the last byte with zeros.
    fn finish(mut self) {
        self.flush_bytes();
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Huffman code tables

/// A complete set of deflate codes, ready to emit. Codes are stored bit-reversed (LSB-first).
pub struct CodeTable {
    lit: [(u32, u32); NUM_LIT],
    dist: [(u32, u32); NUM_DIST],
    /// For each match length 3..=258: length code and its extra bits, combined into one `put`.
    len: Box<[(u32, u32); MAX_MATCH + 1]>,
    /// Block header (BFINAL, BTYPE and, for dynamic codes, the whole tree), as whole bytes...
    prefix: Vec<u8>,
    /// ...plus the bits of its last, partial byte.
    prefix_tail: (u64, u32),
}

impl CodeTable {
    /// Deflate's fixed codes (BTYPE 01).
    fn fixed() -> CodeTable {
        let mut lit_len = [0u8; 288];
        lit_len[..144].fill(8);
        lit_len[144..256].fill(9);
        lit_len[256..280].fill(7);
        lit_len[280..].fill(8);
        // Canonical codes over all 288 symbols (286/287 shift nothing before them, but count for length 8).
        let lit = canonical_codes(&lit_len);
        let dist = canonical_codes(&[5u8; 32]);
        let mut header = Vec::new();
        let mut w = Bits { out: &mut header, acc: 0, n: 0 };
        w.put(1, 1); // BFINAL
        w.put(1, 2); // BTYPE = 01, fixed codes
        let tail = w.flush_bytes();
        Self::build(lit[..NUM_LIT].try_into().unwrap(), dist[..NUM_DIST].try_into().unwrap(), header, tail)
    }

    /// Codes trained on sample bodies (BTYPE 10, dynamic), with the tree header precomputed once.
    fn trained(samples: &[Vec<u8>]) -> CodeTable {
        let mut counter = Counter { lit: [0; NUM_LIT], dist: [0; NUM_DIST] };
        let mut m = Matcher::new();
        for s in samples {
            m.lz77(s, &mut counter);
            counter.lit[256] += 1; // end of block
        }
        // Every symbol keeps a code (frequency >= 1), so any input can be encoded.
        let lit_freq: Vec<u32> = counter.lit.iter().map(|&f| f + 1).collect();
        let dist_freq: Vec<u32> = counter.dist.iter().map(|&f| f + 1).collect();
        let lit_len = huffman_lengths(&lit_freq, 15);
        let dist_len = huffman_lengths(&dist_freq, 15);
        let lit = canonical_codes(&lit_len);
        let dist = canonical_codes(&dist_len);

        // Tree header (RFC 1951 3.2.7): the 286 + 30 code lengths, run-length encoded with the
        // code-length alphabet (0-15 literal lengths, 16 repeat previous, 17/18 runs of zeros).
        let all: Vec<u8> = lit_len.iter().chain(dist_len.iter()).copied().collect();
        let rle = run_length(&all);
        let mut cl_freq = [0u32; 19];
        for &(sym, _, _) in &rle {
            cl_freq[sym as usize] += 1;
        }
        // A code-length code must be complete: make sure at least two symbols are in use.
        if cl_freq.iter().filter(|&&f| f > 0).count() < 2 {
            let spare = if cl_freq[0] == 0 { 0 } else { 1 };
            cl_freq[spare] = 1;
        }
        let cl_len = huffman_lengths(&cl_freq, 7);
        let cl = canonical_codes(&cl_len);
        let hclen = CL_ORDER.iter().rposition(|&s| cl_len[s] != 0).map_or(4, |i| (i + 1).max(4));

        let mut header = Vec::new();
        let mut w = Bits { out: &mut header, acc: 0, n: 0 };
        w.put(1, 1); // BFINAL
        w.put(2, 2); // BTYPE = 10, dynamic codes
        w.put((NUM_LIT - 257) as u32, 5); // HLIT
        w.put((NUM_DIST - 1) as u32, 5); // HDIST
        w.put((hclen - 4) as u32, 4); // HCLEN
        for &s in &CL_ORDER[..hclen] {
            w.put(cl_len[s] as u32, 3);
        }
        for &(sym, extra, extra_bits) in &rle {
            let (code, n) = cl[sym as usize];
            w.put(code, n);
            if extra_bits > 0 {
                w.put(extra as u32, extra_bits as u32);
            }
        }
        let tail = w.flush_bytes();
        Self::build(lit.try_into().unwrap(), dist.try_into().unwrap(), header, tail)
    }

    fn build(lit: [(u32, u32); NUM_LIT], dist: [(u32, u32); NUM_DIST], prefix: Vec<u8>, tail: (u64, u32)) -> CodeTable {
        let mut len = Box::new([(0u32, 0u32); MAX_MATCH + 1]);
        for l in MIN_MATCH.min(3)..=MAX_MATCH {
            let s = len_symbol(l);
            let (code, n) = lit[257 + s];
            let extra = (l as u32 - LEN_BASE[s] as u32) << n;
            len[l] = (code | extra, n + LEN_EXTRA[s] as u32);
        }
        CodeTable { lit, dist, len, prefix, prefix_tail: tail }
    }
}

/// Canonical Huffman codes from code lengths (RFC 1951 3.2.2), bit-reversed for LSB-first output.
fn canonical_codes(lengths: &[u8]) -> Vec<(u32, u32)> {
    let mut bl_count = [0u32; 16];
    for &l in lengths {
        bl_count[l as usize] += 1;
    }
    bl_count[0] = 0;
    let mut next = [0u32; 16];
    let mut code = 0;
    for bits in 1..16 {
        code = (code + bl_count[bits - 1]) << 1;
        next[bits] = code;
    }
    lengths
        .iter()
        .map(|&l| {
            if l == 0 {
                return (0, 0);
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            (c.reverse_bits() >> (32 - l as u32), l as u32)
        })
        .collect()
}

/// Huffman code lengths for `freq`, no longer than `limit`. Symbols with frequency 0 get length 0.
/// If the optimal tree is too deep, frequencies are halved (keeping them >= 1) until it fits.
fn huffman_lengths(freq: &[u32], limit: u8) -> Vec<u8> {
    let mut f: Vec<u64> = freq.iter().map(|&x| x as u64).collect();
    loop {
        let lengths = huffman_once(&f);
        if lengths.iter().all(|&l| l <= limit) {
            return lengths;
        }
        for x in f.iter_mut().filter(|x| **x > 0) {
            *x = (*x / 2).max(1);
        }
    }
}

fn huffman_once(freq: &[u64]) -> Vec<u8> {
    use std::{cmp::Reverse, collections::BinaryHeap};
    let used: Vec<usize> = (0..freq.len()).filter(|&i| freq[i] > 0).collect();
    let mut lengths = vec![0u8; freq.len()];
    if used.len() == 1 {
        lengths[used[0]] = 1;
        return lengths;
    }
    // Nodes 0..n are leaves; parents are appended. Heap holds (weight, node).
    let mut parent: Vec<usize> = vec![usize::MAX; used.len()];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> =
        used.iter().enumerate().map(|(node, &sym)| Reverse((freq[sym], node))).collect();
    while heap.len() > 1 {
        let Reverse((wa, a)) = heap.pop().unwrap();
        let Reverse((wb, b)) = heap.pop().unwrap();
        let p = parent.len();
        parent.push(usize::MAX);
        parent[a] = p;
        parent[b] = p;
        heap.push(Reverse((wa + wb, p)));
    }
    for (node, &sym) in used.iter().enumerate() {
        let (mut depth, mut x) = (0u8, node);
        while parent[x] != usize::MAX {
            depth = depth.saturating_add(1);
            x = parent[x];
        }
        lengths[sym] = depth;
    }
    lengths
}

/// Run-length encode code lengths: (symbol, extra value, extra bit count).
fn run_length(lengths: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lengths.len() {
        let v = lengths[i];
        let mut run = lengths[i..].iter().take_while(|&&x| x == v).count();
        i += run;
        if v == 0 {
            while run >= 11 {
                let k = run.min(138);
                out.push((18, (k - 11) as u8, 7));
                run -= k;
            }
            if run >= 3 {
                out.push((17, (run - 3) as u8, 3));
                run = 0;
            }
        } else {
            out.push((v, 0, 0));
            run -= 1;
            while run >= 3 {
                let k = run.min(6);
                out.push((16, (k - 3) as u8, 2));
                run -= k;
            }
        }
        out.extend(std::iter::repeat_n((v, 0, 0), run));
    }
    out
}

fn len_symbol(l: usize) -> usize {
    if l == MAX_MATCH { 28 } else { LEN_BASE.iter().rposition(|&b| b as usize <= l).unwrap() }
}

#[inline(always)]
fn dist_symbol(d: usize) -> usize {
    if d <= 4 {
        return d - 1;
    }
    let x = (d - 1) as u32;
    let b = 31 - x.leading_zeros(); // floor(log2(x)), >= 2
    (2 * b + ((x >> (b - 1)) & 1)) as usize
}

// ---------------------------------------------------------------------------------------------
// LZ77 matching

trait Sink {
    fn literal(&mut self, b: u8);
    fn copy(&mut self, len: usize, dist: usize);
}

struct Counter {
    lit: [u32; NUM_LIT],
    dist: [u32; NUM_DIST],
}

impl Sink for Counter {
    fn literal(&mut self, b: u8) {
        self.lit[b as usize] += 1;
    }
    fn copy(&mut self, len: usize, dist: usize) {
        self.lit[257 + len_symbol(len)] += 1;
        self.dist[dist_symbol(dist)] += 1;
    }
}

struct Emit<'a, 'b> {
    w: &'a mut Bits<'b>,
    t: &'a CodeTable,
}

impl Sink for Emit<'_, '_> {
    #[inline(always)]
    fn literal(&mut self, b: u8) {
        let (code, n) = self.t.lit[b as usize];
        self.w.put(code, n);
    }
    #[inline(always)]
    fn copy(&mut self, len: usize, dist: usize) {
        let (code, n) = self.t.len[len];
        self.w.put(code, n);
        let s = dist_symbol(dist);
        let (dcode, dn) = self.t.dist[s];
        self.w.put(dcode | ((dist - DIST_BASE[s] as usize) as u32) << dn, dn + DIST_EXTRA[s] as u32);
    }
}

/// Per-thread matcher state: the hash table of recent 4-byte sequences.
pub struct Matcher {
    head: Box<[u32]>,
    base: u32,
}

impl Matcher {
    fn new() -> Matcher {
        Matcher { head: vec![0; HASH_SIZE].into_boxed_slice(), base: 1 }
    }

    /// Greedy LZ77: for each position, look up the last position with the same 4 bytes; if they
    /// really match and are within the 32 KB window, emit a copy of the longest run, else a literal.
    fn lz77(&mut self, input: &[u8], sink: &mut impl Sink) {
        let n = input.len();
        if self.base as u64 + n as u64 + 1 >= u32::MAX as u64 {
            self.head.fill(0);
            self.base = 1;
        }
        let mut i = 0;
        while i + MIN_MATCH <= n {
            let v = u32::from_le_bytes(input[i..i + 4].try_into().unwrap());
            let h = (v.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize;
            let pos = self.base + i as u32;
            let cand = std::mem::replace(&mut self.head[h], pos);
            if cand >= self.base {
                let c = (cand - self.base) as usize;
                if i - c <= WINDOW && input[c..c + 4] == input[i..i + 4] {
                    let max = (n - i).min(MAX_MATCH);
                    let len = MIN_MATCH + common_prefix(&input[c + MIN_MATCH..], &input[i + MIN_MATCH..], max - MIN_MATCH);
                    sink.copy(len, i - c);
                    i += len;
                    continue;
                }
            }
            sink.literal(input[i]);
            i += 1;
        }
        for &b in &input[i..] {
            sink.literal(b);
        }
        self.base += n as u32 + 1;
    }

    fn gzip(&mut self, table: &CodeTable, input: &[u8], out: &mut Vec<u8>) {
        out.reserve(input.len() / 2 + table.prefix.len() + 64);
        out.extend_from_slice(&GZIP_HEADER);
        out.extend_from_slice(&table.prefix);
        let mut w = Bits { out, acc: table.prefix_tail.0, n: table.prefix_tail.1 };
        self.lz77(input, &mut Emit { w: &mut w, t: table });
        let (eob, n) = table.lit[256];
        w.put(eob, n);
        w.finish();
        out.extend_from_slice(&crc32fast::hash(input).to_le_bytes());
        out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    }
}

/// Length of the common prefix of `a` and `b`, at most `max`, 8 bytes at a time.
#[inline(always)]
fn common_prefix(a: &[u8], b: &[u8], max: usize) -> usize {
    let mut l = 0;
    while l + 8 <= max {
        let x = u64::from_le_bytes(a[l..l + 8].try_into().unwrap()) ^ u64::from_le_bytes(b[l..l + 8].try_into().unwrap());
        if x != 0 {
            return l + (x.trailing_zeros() / 8) as usize;
        }
        l += 8;
    }
    while l < max && a[l] == b[l] {
        l += 1;
    }
    l
}

// ---------------------------------------------------------------------------------------------
// Training corpus: synthetic feed bodies in the shape the API returns (no database data).

const ADJECTIVES: [&str; 20] = [
    "quiet", "brave", "clever", "sunny", "rusty", "swift", "lazy", "mellow", "sharp", "wild", "cosmic", "tiny", "golden",
    "silver", "happy", "grumpy", "curious", "lucky", "salty", "zesty",
];
const NOUNS: [&str; 20] = [
    "otter", "falcon", "badger", "comet", "river", "maple", "pixel", "walrus", "ember", "glacier", "lantern", "meadow",
    "nebula", "orchid", "pebble", "quartz", "raven", "sparrow", "thistle", "willow",
];
const WORDS: &str = "the a an and but or so because while after before just really very kind of sort of maybe \
    probably server database request latency cache index query benchmark cpu memory disk network throughput users \
    coffee morning weekend project deploy release bug feature test rewrite refactor commit branch merge review \
    thinking building shipping learning reading writing debugging measuring watching waiting running fast slow small \
    big cheap simple boring clever weird surprising honest careful lucky tired ready done broken today tonight \
    tomorrow again finally never always sometimes usually this that these those here there something nothing \
    someone linux ubuntu kernel socket keepalive pool";

fn training_corpus() -> Vec<Vec<u8>> {
    let words: Vec<&str> = WORDS.split_whitespace().collect();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut feeds = Vec::new();
    for feed in 0..8 {
        let mut s = String::from("{\"posts\":[");
        for p in 0..20 {
            let user = format!("{}_{}_{}", ADJECTIVES[rnd(20)], NOUNS[rnd(20)], 1 + rnd(20_000));
            let ts = format!("2026-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", 1 + rnd(12), 1 + rnd(28), rnd(24), rnd(60), rnd(60), rnd(1000));
            // Half the feeds look like load-test posts (the newest posts under load), half like seed posts.
            let body = if feed % 2 == 0 {
                format!("{user} says hi at {ts} (VU {}, iter {})", 1 + rnd(100_000), 1 + rnd(50))
            } else {
                let n = 12 + rnd(20);
                let mut b: Vec<&str> = (0..n).map(|_| words[rnd(words.len())]).collect();
                b[0] = ["TIL", "Update:", "Honestly,", "PSA:", "Okay so"][rnd(5)];
                format!("{}.", b.join(" "))
            };
            if p > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "{{\"id\":{},\"body\":\"{body}\",\"created_at\":\"{ts}\",\"author\":\"{user}\",\"like_count\":{}}}",
                500_000 + rnd(100_000),
                rnd(40)
            ));
        }
        s.push_str("]}");
        feeds.push(s.into_bytes());
    }
    feeds
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn gunzip(data: &[u8], max: usize) -> Vec<u8> {
        let mut out = vec![0; max + 1];
        let n = libdeflater::Decompressor::new().gzip_decompress(data, &mut out).expect("valid gzip");
        out.truncate(n);
        out
    }

    fn inputs() -> Vec<Vec<u8>> {
        let mut v = training_corpus();
        v.push(Vec::new());
        v.push(b"a".to_vec());
        v.push(b"abc".to_vec());
        v.push(vec![b'x'; 100_000]); // long runs: overlapping copies, MAX_MATCH
        let mut seed = 12345u64;
        for size in [1, 5, 100, 1000, 40_000, 70_000] {
            let random: Vec<u8> = (0..size)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            v.push(random);
        }
        v.push("unicode: é ü 漢字 🚀 ".repeat(200).into_bytes());
        v
    }

    #[test]
    fn round_trips_both_tables() {
        for table in [CodeTable::trained(&training_corpus()), CodeTable::fixed()] {
            let mut m = Matcher::new();
            for input in inputs() {
                for _ in 0..2 {
                    // twice: the second run reuses the hash table with a new base
                    let mut out = b"HEADERS".to_vec(); // compress_into appends after existing bytes
                    m.gzip(&table, &input, &mut out);
                    assert_eq!(&out[..7], b"HEADERS");
                    assert_eq!(gunzip(&out[7..], input.len()), input, "round trip of {} bytes", input.len());
                }
            }
        }
    }

    #[test]
    fn base_wraps_around() {
        let table = CodeTable::trained(&training_corpus());
        let mut m = Matcher::new();
        let input = &training_corpus()[0];
        m.base = u32::MAX - 1000;
        let mut out = Vec::new();
        m.gzip(&table, input, &mut out);
        assert_eq!(gunzip(&out, input.len()), *input);
        assert!(m.base < 100_000);
    }

    #[test]
    fn distance_symbols() {
        for d in 1..=WINDOW {
            let s = DIST_BASE.iter().rposition(|&b| b as usize <= d).unwrap();
            assert_eq!(dist_symbol(d), s, "distance {d}");
        }
    }

    #[test]
    fn fixed_codes_match_rfc() {
        let t = CodeTable::fixed();
        let rev = |code: u32, n: u32| code.reverse_bits() >> (32 - n);
        assert_eq!(t.lit[0], (rev(0x30, 8), 8));
        assert_eq!(t.lit[144], (rev(0x190, 9), 9));
        assert_eq!(t.lit[256], (rev(0, 7), 7));
        assert_eq!(t.lit[280], (rev(0xC0, 8), 8));
    }

    /// Speed/size comparison on feed-shaped bodies. Run with:
    /// `cargo test --release gzip::tests::compare -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn compare() {
        use std::time::Instant;
        let mut bodies: Vec<(String, Vec<u8>)> = Vec::new();
        if let Ok(dir) = std::env::var("GZIP_BENCH_DIR") {
            for name in ["feed-seed.json", "feed-load.json"] {
                if let Ok(b) = std::fs::read(format!("{dir}/{name}")) {
                    bodies.push((name.to_string(), b));
                }
            }
        }
        if bodies.is_empty() {
            bodies.push(("synthetic".into(), training_corpus().remove(0)));
        }
        let trained = CodeTable::trained(&training_corpus());
        let fixed = CodeTable::fixed();
        for (name, body) in &bodies {
            let iters = 20_000;
            let mut results = Vec::new();
            let mut time = |label: &str, f: &mut dyn FnMut(&mut Vec<u8>)| {
                let mut out = Vec::with_capacity(16 * 1024);
                f(&mut out);
                let size = out.len();
                assert_eq!(gunzip(&out, body.len()), *body, "{label}");
                let t = Instant::now();
                for _ in 0..iters {
                    out.clear();
                    f(&mut out);
                }
                results.push((label.to_string(), size, t.elapsed().as_secs_f64() / iters as f64 * 1e6));
            };
            time("flate2 L6, new encoder per response (before)", &mut |out| {
                let mut e = flate2::write::GzEncoder::new(out, flate2::Compression::default());
                e.write_all(body).unwrap();
                e.finish().unwrap();
            });
            time("flate2 L1, new encoder per response", &mut |out| {
                let mut e = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
                e.write_all(body).unwrap();
                e.finish().unwrap();
            });
            let mut c1 = flate2::Compress::new(flate2::Compression::fast(), false);
            time("flate2 L1, reused raw deflate (no gzip framing)", &mut |out| {
                c1.reset();
                out.reserve(body.len() + 64);
                c1.compress_vec(body, out, flate2::FlushCompress::Finish).unwrap();
                // add framing so the round-trip check passes
                let raw = std::mem::take(out);
                out.extend_from_slice(&GZIP_HEADER);
                out.extend_from_slice(&raw);
                out.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
                out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            });
            for lvl in [1, 6] {
                let mut c = libdeflater::Compressor::new(libdeflater::CompressionLvl::new(lvl).unwrap());
                time(&format!("libdeflate L{lvl}, reused"), &mut |out| {
                    out.resize(c.gzip_compress_bound(body.len()), 0);
                    let n = c.gzip_compress(body, out).unwrap();
                    out.truncate(n);
                });
            }
            let mut m = Matcher::new();
            time("own, fixed Huffman codes", &mut |out| m.gzip(&fixed, body, out));
            let mut m = Matcher::new();
            time("own, trained Huffman codes", &mut |out| m.gzip(&trained, body, out));

            println!("\n{name}: {} bytes raw", body.len());
            for (label, size, us) in results {
                println!("  {label:50} {size:6} B ({:4.1}%)  {us:6.2} µs", size as f64 * 100.0 / body.len() as f64);
            }
        }
    }
}

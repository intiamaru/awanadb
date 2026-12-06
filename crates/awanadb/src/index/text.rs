//! BM25 full-text index: a sorted term dictionary with posting lists, stored in the segment.
use ahash::AHashMap;

pub const K1: f32 = 1.2;
pub const B: f32 = 0.75;

/// Lower-cased alphanumeric tokens.
pub fn tokenize(s: &str, mut f: impl FnMut(&str)) {
    let mut buf = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() {
            for l in c.to_lowercase() {
                buf.push(l);
            }
        } else if !buf.is_empty() {
            f(&buf);
            buf.clear();
        }
    }
    if !buf.is_empty() {
        f(&buf);
    }
}

pub fn tokens(s: &str) -> Vec<String> {
    let mut v = Vec::new();
    tokenize(s, |t| v.push(t.to_string()));
    v
}

#[derive(Default)]
pub struct Builder {
    /// term → (doc, term frequency), docs in increasing order.
    pub posts: AHashMap<String, Vec<(u32, u32)>>,
    pub doclen: Vec<u32>,
    pub total: u64,
    pub docs: u64,
}

impl Builder {
    /// Adds the next document (row). `None` = the row has no text.
    pub fn add(&mut self, text: Option<&str>) {
        let doc = self.doclen.len() as u32;
        let Some(t) = text else {
            self.doclen.push(0);
            return;
        };
        let mut n = 0u32;
        tokenize(t, |tok| {
            n += 1;
            let p = self.posts.entry(tok.to_string()).or_default();
            match p.last_mut() {
                Some(l) if l.0 == doc => l.1 += 1,
                _ => p.push((doc, 1)),
            }
        });
        self.doclen.push(n);
        self.total += n as u64;
        self.docs += 1;
    }
}

pub fn idf(n_docs: f64, df: f64) -> f32 {
    (1.0 + (n_docs - df + 0.5) / (df + 0.5)).ln() as f32
}

#[inline]
pub fn bm25(tf: f32, dl: f32, avgdl: f32, idf: f32) -> f32 {
    idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * dl / avgdl.max(1.0)))
}

/// The stored index: slices into the mapped segment.
pub struct View<'a> {
    pub term_bytes: &'a [u8],
    pub term_offs: &'a [u64],
    pub post_offs: &'a [u64],
    /// (doc, tf) pairs.
    pub posts: &'a [u32],
    pub doclen: &'a [u32],
    pub docs: u64,
    pub avgdl: f32,
}

impl<'a> View<'a> {
    fn term(&self, i: usize) -> &[u8] {
        &self.term_bytes[self.term_offs[i] as usize..self.term_offs[i + 1] as usize]
    }
    pub fn postings(&self, term: &str) -> &'a [u32] {
        let n = self.term_offs.len().saturating_sub(1);
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.term(mid) < term.as_bytes() {
                lo = mid + 1
            } else {
                hi = mid
            }
        }
        if lo < n && self.term(lo) == term.as_bytes() {
            &self.posts[self.post_offs[lo] as usize * 2..self.post_offs[lo + 1] as usize * 2]
        } else {
            &[]
        }
    }
    /// Adds each matching document's BM25 score to `acc`.
    pub fn score(&self, query: &[String], acc: &mut AHashMap<u32, f32>) {
        for t in query {
            let p = self.postings(t);
            if p.is_empty() {
                continue;
            }
            let w = idf(self.docs as f64, (p.len() / 2) as f64);
            for pair in p.chunks_exact(2) {
                let dl = self.doclen[pair[0] as usize] as f32;
                *acc.entry(pair[0]).or_insert(0.0) += bm25(pair[1] as f32, dl, self.avgdl, w);
            }
        }
    }
}

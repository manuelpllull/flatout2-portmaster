//! Catalogs (scripts/catalog_io.py format), held with identical blocks shared: d3dx9_30.dll's full
//! catalog lists 4.8 million blocks of which ~130,000 differ.

use crate::disasm::{Func, Kind};
use crate::fx::FxMap;
use crate::json::{int_list, py_str};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CBlock {
    pub start: u32,
    pub end: u32,
    /// sorted, unique (as written)
    pub succ: Vec<u32>,
    pub exit: u8,
}

#[derive(Clone, Debug, Default)]
pub struct CFunc {
    pub address: u32,
    pub end: i64,
    pub size: i64,
    pub alias: bool,
    pub is_thunk: bool,
    pub jump_targets: Vec<u32>,
    pub calls_to: Vec<u32>,
    /// indices into Catalog::blocks, in the catalog's order (by start)
    pub blocks: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Head {
    pub exe: String,
    pub image_base: u32,
    pub code_start: u32,
    pub code_end: u32,
}

#[derive(Default)]
pub struct Catalog {
    pub head: Head,
    /// sorted by address
    pub funcs: Vec<CFunc>,
    pub blocks: Vec<CBlock>,
    index: FxMap<CBlock, u32>,
}

impl Catalog {
    pub fn new(head: Head) -> Self {
        Catalog { head, ..Default::default() }
    }

    pub fn intern(&mut self, b: CBlock) -> u32 {
        if let Some(&i) = self.index.get(&b) {
            return i;
        }
        let i = self.blocks.len() as u32;
        self.blocks.push(b.clone());
        self.index.insert(b, i);
        i
    }

    /// A function out of discovery, in catalog form (run_lift.py cmd_catalog's dict).
    pub fn add_discovered(&mut self, f: &Func) {
        let mut jt: Vec<u32> = f.jump_targets.iter().copied().collect();
        jt.sort_unstable();
        let mut calls: Vec<u32> = f.calls_to.iter().copied().collect();
        calls.sort_unstable();
        let mut blocks = Vec::with_capacity(f.blocks.len());
        for b in &f.blocks {
            let mut succ = b.succ.clone();
            succ.sort_unstable();
            succ.dedup();
            blocks.push(self.intern(CBlock { start: b.start, end: b.end, succ, exit: b.is_exit as u8 }));
        }
        self.funcs.push(CFunc {
            address: f.address,
            end: f.end,
            size: f.size,
            alias: f.kind == Kind::Alias,
            is_thunk: f.is_thunk,
            jump_targets: jt,
            calls_to: calls,
            blocks,
        });
    }

    /// cat["functions"].sort(key=address): stable
    pub fn sort(&mut self) {
        self.funcs.sort_by_key(|f| f.address);
    }

    pub fn write(&self, path: &str) {
        let f = File::create(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut w = BufWriter::with_capacity(1 << 20, f);
        let mut s = String::from("{\"exe\": ");
        py_str(&self.head.exe, &mut s);
        let _ = write!(
            s,
            ", \"image_base\": {}, \"code_start\": {}, \"code_end\": {}, \"functions\": [",
            self.head.image_base, self.head.code_start, self.head.code_end
        );
        w.write_all(s.as_bytes()).unwrap();
        for (k, f) in self.funcs.iter().enumerate() {
            s.clear();
            if k > 0 {
                s.push_str(", ");
            }
            let _ = write!(
                s,
                "{{\"address\": {}, \"end\": {}, \"size\": {}, \"entry_kind\": \"{}\", \"is_thunk\": {}, \"jump_targets\": ",
                f.address,
                f.end,
                f.size,
                if f.alias { "alias" } else { "start" },
                f.is_thunk
            );
            int_list(&f.jump_targets, &mut s);
            s.push_str(", \"calls_to\": ");
            int_list(&f.calls_to, &mut s);
            s.push_str(", \"blocks\": [");
            for (j, &bi) in f.blocks.iter().enumerate() {
                let b = &self.blocks[bi as usize];
                if j > 0 {
                    s.push_str(", ");
                }
                let _ = write!(s, "[{}, {}, ", b.start, b.end);
                int_list(&b.succ, &mut s);
                let _ = write!(s, ", {}]", b.exit);
            }
            s.push_str("]}");
            w.write_all(s.as_bytes()).unwrap();
        }
        w.write_all(b"]}").unwrap();
        w.flush().unwrap();
    }

    pub fn read(path: &str) -> Catalog {
        let file = File::open(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut r = Reader { r: BufReader::with_capacity(1 << 20, file), peeked: None };
        let mut cat = Catalog::default();
        r.ws();
        if r.peek() == Some(0xEF) {
            for _ in 0..3 {
                r.next_byte();
            }
        }
        r.expect(b'{');
        loop {
            let k = r.key();
            match k.as_str() {
                "exe" => cat.head.exe = r.string(),
                "image_base" => cat.head.image_base = r.int() as u32,
                "code_start" => cat.head.code_start = r.int() as u32,
                "code_end" => cat.head.code_end = r.int() as u32,
                "functions" => {
                    r.expect(b'[');
                    break;
                }
                other => panic!("catalog: unexpected key {other}"),
            }
            r.expect(b',');
        }
        loop {
            r.ws();
            match r.peek() {
                Some(b']') => break,
                Some(b',') => r.peeked = None,
                _ => {}
            }
            r.expect(b'{');
            let mut f = CFunc::default();
            loop {
                let k = r.key();
                match k.as_str() {
                    "address" => f.address = r.int() as u32,
                    "end" => f.end = r.int(),
                    "size" => f.size = r.int(),
                    "entry_kind" => f.alias = r.string() == "alias",
                    "is_thunk" => f.is_thunk = r.boolean(),
                    "jump_targets" => f.jump_targets = r.int_list(),
                    "calls_to" => f.calls_to = r.int_list(),
                    "blocks" => {
                        r.expect(b'[');
                        r.ws();
                        if r.peek() == Some(b']') {
                            r.peeked = None;
                        } else {
                            loop {
                                r.expect(b'[');
                                let s = r.int() as u32;
                                r.expect(b',');
                                let e = r.int() as u32;
                                r.expect(b',');
                                let succ = r.int_list();
                                r.expect(b',');
                                let x = r.int() as u8;
                                r.expect(b']');
                                let bi = cat.intern(CBlock { start: s, end: e, succ, exit: x });
                                f.blocks.push(bi);
                                r.ws();
                                match r.next_byte() {
                                    Some(b',') => continue,
                                    Some(b']') => break,
                                    x => panic!("catalog: bad blocks {:?}", x),
                                }
                            }
                        }
                    }
                    other => panic!("catalog: unexpected function key {other}"),
                }
                r.ws();
                match r.next_byte() {
                    Some(b',') => continue,
                    Some(b'}') => break,
                    x => panic!("catalog: bad function {:?}", x),
                }
            }
            cat.funcs.push(f);
        }
        cat
    }
}

struct Reader {
    r: BufReader<File>,
    peeked: Option<u8>,
}

impl Reader {
    fn next_byte(&mut self) -> Option<u8> {
        if let Some(b) = self.peeked.take() {
            return Some(b);
        }
        let mut b = [0u8; 1];
        match self.r.read(&mut b) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }
    fn peek(&mut self) -> Option<u8> {
        if self.peeked.is_none() {
            self.peeked = self.next_byte();
        }
        self.peeked
    }
    fn ws(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\n' || b == b'\r' || b == b'\t' {
                self.peeked = None;
            } else {
                break;
            }
        }
    }
    fn expect(&mut self, c: u8) {
        self.ws();
        let b = self.next_byte();
        assert_eq!(b, Some(c), "catalog: expected '{}'", c as char);
    }
    fn string(&mut self) -> String {
        self.expect(b'"');
        let mut s = Vec::new();
        loop {
            let b = self.next_byte().expect("catalog: eof in string");
            match b {
                b'"' => break,
                b'\\' => {
                    let e = self.next_byte().unwrap();
                    match e {
                        b'u' => {
                            let mut h = String::new();
                            for _ in 0..4 {
                                h.push(self.next_byte().unwrap() as char);
                            }
                            let c = char::from_u32(u32::from_str_radix(&h, 16).unwrap()).unwrap_or('?');
                            let mut buf = [0u8; 4];
                            s.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                        }
                        b'n' => s.push(b'\n'),
                        b't' => s.push(b'\t'),
                        b'r' => s.push(b'\r'),
                        other => s.push(other),
                    }
                }
                _ => s.push(b),
            }
        }
        String::from_utf8_lossy(&s).into_owned()
    }
    fn int(&mut self) -> i64 {
        self.ws();
        let mut neg = false;
        if self.peek() == Some(b'-') {
            neg = true;
            self.peeked = None;
        }
        let mut v: i64 = 0;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                v = v * 10 + (b - b'0') as i64;
                self.peeked = None;
            } else {
                break;
            }
        }
        if neg {
            -v
        } else {
            v
        }
    }
    fn boolean(&mut self) -> bool {
        self.ws();
        let t = self.peek() == Some(b't');
        for _ in 0..(if t { 4 } else { 5 }) {
            self.next_byte();
        }
        t
    }
    fn int_list(&mut self) -> Vec<u32> {
        self.expect(b'[');
        let mut out = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.peeked = None;
            return out;
        }
        loop {
            out.push(self.int() as u32);
            self.ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b']') => break,
                x => panic!("catalog: bad list {:?}", x),
            }
        }
        out
    }
    fn key(&mut self) -> String {
        let k = self.string();
        self.expect(b':');
        k
    }
}

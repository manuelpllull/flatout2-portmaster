//! Port of scripts/lw (analyze.py, annotate.py strip/apply/header) and scripts/x87float.py: the local
//! x87 window data for the lifted C, written the way Python writes it on Linux (LF).
//!
//! analyze.py re-reads every source file on every fixpoint pass. Here each file is read once into a
//! compact form that keeps only the statements the analysis can see (labels, x87 stack operations,
//! calls, tail jumps, returns, gotos): a statement with none of these never changes a result (the
//! depth only merges at labels, and a no-op statement at a negative depth is already covered by the
//! minimum-depth checks).

use crate::fx::FxMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

const BAD: [&str; 6] = ["RECOMP_HOOK(", "CPUID", "RECOMP_UNIMPL", "__asm", "RECOMP_REGS_OUT()", "RECOMP_REGS_IN()"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tail {
    None,
    Const(u32),
    /// a merged group's wrapper (lift --merge-shared): the body, and this wrapper's entry
    Group(u32, u32),
    Default,
    Dyn,
}

struct Stmt {
    label: Option<u32>,
    need: i32,
    dd: i32,
    calls: Vec<u32>,
    icall: bool,
    tail: Tail,
    has_itail: bool,
    gotos: Vec<u32>,
    any_goto: bool,
    ret_call: bool,     // 'RECOMP_RETURN()' in c
    ret_word: bool,     // 'RECOMP_RETURN' in c
    starts_goto: bool,  // c.startswith('goto ')
    starts_ret: bool,   // c.startswith('return')
    first_sub: String,  // c[c.find('sub_'):][:12]
    /// `if (_ge == 0xX) goto L_X;`: a merged group body's extra entry (lift --merge-shared)
    entry: Option<u32>,
}

struct FuncIr {
    addr: u32,
    has_fp: bool,
    bad: Vec<&'static str>,
    st: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub struct Info {
    pub fp: bool,
    pub lw: bool,
    pub delta: Option<i32>,
    pub k: i32,
    pub icd: Vec<i32>,
    pub cgs: Vec<(String, i32)>,
    pub why: String,
    /// labels reached at two different depths (a merged group's entries that disagree with its body)
    pub merge_at: Vec<u32>,
    /// a merged group body's extra entries and the x87 depth (pushes) the body has at their labels
    pub entry_depths: Vec<(u32, i32)>,
}

fn hex8(s: &str) -> Option<u32> {
    if s.len() < 8 {
        return None;
    }
    let h = &s[..8];
    if h.bytes().all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c)) {
        u32::from_str_radix(h, 16).ok()
    } else {
        None
    }
}

/// `^void (sub_[0-9A-F]{8})\(void\) \{` with re.M: (start, end of match, address)
fn func_heads(s: &str) -> Vec<(usize, usize, u32)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut pos = 0;
    while let Some(p) = s[pos..].find("void sub_") {
        let at = pos + p;
        pos = at + 1;
        if at > 0 && b[at - 1] != b'\n' {
            continue;
        }
        let rest = &s[at + 9..];
        if let Some(a) = hex8(rest) {
            if rest[8..].starts_with("(void) {") {
                out.push((at, at + 9 + 8 + 8, a));
            }
        }
    }
    out
}

/// every `L_XXXXXXXX` inside `goto L_X;`
fn gotos(c: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(p) = c[pos..].find("goto L_") {
        let at = pos + p + 7;
        pos = at;
        if let Some(a) = hex8(&c[at..]) {
            if c[at + 8..].starts_with(';') {
                out.push(a);
                pos = at + 9;
            }
        }
    }
    out
}

fn calls(c: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(p) = c[pos..].find("RECOMP_CALL(sub_") {
        let at = pos + p + 16;
        pos = at;
        if let Some(a) = hex8(&c[at..]) {
            if c[at + 8..].starts_with(')') {
                out.push(a);
                pos = at + 9;
            }
        }
    }
    out
}

fn has_icall(c: &str) -> bool {
    if c.contains("RECOMP_ICALL(") {
        return true;
    }
    // RECOMP_ICALL_LW(-?\d+, *
    let mut pos = 0;
    while let Some(p) = c[pos..].find("RECOMP_ICALL_LW(") {
        let mut i = pos + p + 16;
        pos = i;
        let b = c.as_bytes();
        if i < b.len() && b[i] == b'-' {
            i += 1;
        }
        let d0 = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i > d0 && i < b.len() && b[i] == b',' {
            return true;
        }
    }
    false
}

/// RECOMP_ITAIL\(0x([0-9A-Fa-f]{8})u?\)
fn itail_const(c: &str) -> Option<u32> {
    let mut pos = 0;
    while let Some(p) = c[pos..].find("RECOMP_ITAIL(0x") {
        let at = pos + p + 15;
        pos = at;
        if c.len() >= at + 8 {
            let h = &c[at..at + 8];
            if h.bytes().all(|x| x.is_ascii_hexdigit()) {
                let r = &c[at + 8..];
                if r.starts_with(')') || r.starts_with("u)") {
                    return u32::from_str_radix(h, 16).ok();
                }
            }
        }
    }
    None
}

/// analyze.ops: (max slots read or popped, pushes - pops)
fn ops(c: &str) -> (i32, i32) {
    let b = c.as_bytes();
    let mut need = 0;
    for pat in ["_st[", "g_st_i64["] {
        let mut pos = 0;
        while let Some(p) = c[pos..].find(pat) {
            let at = pos + p + pat.len();
            pos = pos + p + 1;
            if at + 1 < b.len() + 1 && at < b.len() && b[at].is_ascii_digit() && at + 1 < b.len() && b[at + 1] == b']' {
                need = need.max((b[at] - b'0') as i32 + 1);
            }
        }
    }
    let mut pos = 0;
    while let Some(p) = c[pos..].find("fp_xch(") {
        let at = pos + p + 7;
        pos = pos + p + 1;
        if at + 1 < b.len() && b[at].is_ascii_digit() && b[at + 1] == b')' {
            need = need.max((b[at] - b'0') as i32 + 1);
        }
    }
    let pops = c.matches("fp_pop()").count() as i32;
    let pushes = (c.matches("fp_push(").count() + c.matches("fp_push_i64(").count()) as i32;
    (need.max(pops), pushes - pops)
}

fn parse_func(addr: u32, body: &str) -> FuncIr {
    let has_fp = body.contains("fp_push") || body.contains("fp_pop()");
    let bad: Vec<&'static str> = BAD.iter().copied().filter(|b| body.contains(b)).collect();
    let mut st = Vec::new();
    for line in body.split('\n') {
        let mut t = line.trim();
        if t.starts_with("L_") && t.len() >= 11 && t.as_bytes()[10] == b':' {
            if let Some(l) = hex8(&t[2..]) {
                st.push(Stmt {
                    label: Some(l),
                    need: 0,
                    dd: 0,
                    calls: vec![],
                    icall: false,
                    tail: Tail::None,
                    has_itail: false,
                    gotos: vec![],
                    any_goto: false,
                    ret_call: false,
                    ret_word: false,
                    starts_goto: false,
                    starts_ret: false,
                    first_sub: String::new(),
                    entry: None,
                });
                t = t[11..].trim();
            }
        }
        let c = match t.find("/*") {
            Some(i) => &t[..i],
            None => t,
        }
        .trim();
        if c.is_empty() {
            continue;
        }
        let (need, dd) = ops(c);
        let cl = calls(c);
        let icall = has_icall(c);
        // a merged group's entry wrapper (lift --merge-shared): a tail jump to the group's body
        let group_body = c.find("RECOMP_GROUP_ENTRY(").and_then(|i| c[i..].find(", sub_").map(|j| i + j + 6)).and_then(|j| hex8(&c[j..]));
        let has_itail = c.contains("RECOMP_ITAIL") || group_body.is_some();
        let tail = if let Some(b) = group_body {
            Tail::Group(b, addr)
        } else if !has_itail {
            Tail::None
        } else if let Some(t) = itail_const(c) {
            Tail::Const(t)
        } else if c.contains("default:") {
            Tail::Default
        } else {
            Tail::Dyn
        };
        // a group body's entry selector: its label's depth is the one the body's own flow gives it
        let entry = if c.starts_with("if (_ge == 0x") { hex8(&c[13..]) } else { None };
        let g = if entry.is_some() { Vec::new() } else { gotos(c) };
        let s = Stmt {
            label: None,
            need,
            dd,
            icall,
            tail,
            has_itail,
            any_goto: !g.is_empty(),
            gotos: g,
            ret_call: c.contains("RECOMP_RETURN()"),
            ret_word: c.contains("RECOMP_RETURN"),
            starts_goto: c.starts_with("goto "),
            starts_ret: c.starts_with("return"),
            first_sub: if cl.is_empty() {
                String::new()
            } else {
                let i = c.find("sub_").unwrap();
                c[i..(i + 12).min(c.len())].to_string()
            },
            calls: cl,
            entry,
        };
        let noop = s.need == 0
            && s.dd == 0
            && s.calls.is_empty()
            && !s.icall
            && !s.has_itail
            && !s.any_goto
            && !s.ret_word
            && !s.starts_goto
            && !s.starts_ret
            && s.entry.is_none();
        if !noop {
            st.push(s);
        }
    }
    FuncIr { addr, has_fp, bad, st }
}

fn guess_icall(st: &[Stmt], i: usize) -> i32 {
    let mut avail = 0;
    for s in &st[i + 1..] {
        if s.label.is_some() {
            return 0;
        }
        if !s.calls.is_empty() || s.icall || s.has_itail || s.ret_word {
            return 0;
        }
        if s.need > avail {
            return 1;
        }
        avail += s.dd;
        if s.starts_goto || s.any_goto {
            return 0;
        }
    }
    0
}

/// A merged group body's entry that its own flow never reaches starts at depth `seeds[entry]` (0 at first). When its
/// flow then meets a label the body reached at another depth, the whole entry is shifted by the difference and the
/// analysis run again (once per entry at most): the entry's code is the body's own, at the body's depth there.
fn analyze(f: &FuncIr, deltas: &FxMap<u32, i32>, entry_d: &FxMap<u32, i32>) -> Info {
    let mut seeds: FxMap<u32, i32> = FxMap::default();
    let n = f.st.iter().filter(|s| s.entry.is_some()).count();
    for _ in 0..=n {
        let (r, fix) = analyze_seeded(f, deltas, entry_d, &seeds);
        match fix {
            Some((e, sh)) if r.why == "merge" && !seeds.contains_key(&e) => {
                seeds.insert(e, sh);
            }
            _ => return r,
        }
    }
    analyze_seeded(f, deltas, entry_d, &seeds).0
}

fn analyze_seeded(f: &FuncIr, deltas: &FxMap<u32, i32>, entry_d: &FxMap<u32, i32>, seeds: &FxMap<u32, i32>) -> (Info, Option<(u32, i32)>) {
    let st = &f.st;
    let mut labels: FxMap<u32, usize> = FxMap::default();
    for (i, s) in st.iter().enumerate() {
        if let Some(l) = s.label {
            labels.insert(l, i);
        }
    }
    let icall_idx: Vec<usize> = (0..st.len()).filter(|&i| st[i].label.is_none() && st[i].icall).collect();
    let icd: FxMap<usize, i32> = icall_idx.iter().map(|&i| (i, guess_icall(st, i))).collect();
    let mut depth: Vec<Option<i32>> = vec![None; st.len() + 1];
    let mut work: Vec<(usize, i32, Option<u32>)> = vec![(0, 0, None)];
    let mut origin: Vec<Option<u32>> = vec![None; st.len() + 1];
    let mut fix: Option<(u32, i32)> = None;
    let mut ret: std::collections::BTreeSet<i32> = Default::default();
    let mut err: Option<&str> = None;
    let mut merge_at: Vec<u32> = Vec::new();
    let (mut maxpush, mut minpop, mut maxacc) = (0i32, 0i32, -99i32);
    let mut unknown = false;
    let mut dyn_tail = false;
    let mut guessed: std::collections::BTreeMap<usize, i32> = Default::default();
    let entries: Vec<u32> = st.iter().filter_map(|s| s.entry).collect();
    let mut next_entry = 0;
    loop {
    while let Some((mut i, mut d, o)) = work.pop() {
        while i < st.len() {
            if let Some(x) = depth[i] {
                if x != d {
                    err = Some("merge");
                    if let Some(e) = o {
                        if origin[i] != o && fix.is_none() {
                            fix = Some((e, x - d));
                        }
                    }
                    if let Some(l) = st[i].label {
                        merge_at.push(l);
                    }
                }
                break;
            }
            depth[i] = Some(d);
            origin[i] = o;
            let s = &st[i];
            if s.label.is_some() || s.entry.is_some() {
                i += 1;
                continue;
            }
            if s.has_itail {
                match s.tail {
                    Tail::Const(t) => match deltas.get(&t) {
                        None => unknown = true,
                        Some(dl) => {
                            ret.insert(d + dl);
                        }
                    },
                    Tail::Group(b, x) => match (deltas.get(&b), entry_d.get(&x)) {
                        (Some(dl), Some(dx)) => {
                            ret.insert(d + dl - dx);
                        }
                        _ => unknown = true,
                    },
                    Tail::Default => {}
                    _ => dyn_tail = true,
                }
                for g in &s.gotos {
                    if let Some(&li) = labels.get(g) {
                        work.push((li, d, o));
                    }
                }
                break;
            }
            for c in &s.calls {
                let dl = match deltas.get(c) {
                    Some(&v) => v,
                    None => {
                        let g = guess_icall(st, i);
                        guessed.insert(i, g);
                        g
                    }
                };
                d += dl;
            }
            if let Some(v) = icd.get(&i) {
                d += v;
            }
            maxacc = maxacc.max(s.need - d);
            d += s.dd;
            maxpush = maxpush.max(d);
            minpop = minpop.min(d);
            if s.ret_call {
                ret.insert(d);
                break;
            }
            for g in &s.gotos {
                match labels.get(g) {
                    Some(&li) => work.push((li, d, o)),
                    None => err = Some("goto outside"),
                }
            }
            if s.starts_goto || s.starts_ret {
                break;
            }
            i += 1;
        }
    }
        // the group's entries the body's flow never reached start at depth 0 (their own frame)
        let mut seeded = false;
        while next_entry < entries.len() {
            let l = entries[next_entry];
            next_entry += 1;
            if let Some(&li) = labels.get(&l) {
                if depth[li].is_none() {
                    work.push((li, seeds.get(&l).copied().unwrap_or(0), Some(l)));
                    seeded = true;
                    break;
                }
            }
        }
        if !seeded {
            break;
        }
    }
    let entry_depths: Vec<(u32, i32)> =
        entries.iter().filter_map(|l| labels.get(l).and_then(|&li| depth[li]).map(|d| (*l, d))).collect();
    let strict = !icall_idx.is_empty() || !guessed.is_empty();
    let mut shape = err.is_none() && !unknown && ret.len() <= 1 && maxpush <= 8 && minpop >= -8 && maxacc <= 8;
    if strict {
        shape = shape && minpop >= 0 && maxacc <= 0;
    }
    let ok = shape && f.bad.is_empty();
    let delta = if shape && !dyn_tail { Some(ret.iter().next().copied().unwrap_or(0)) } else { None };
    let why = if !f.bad.is_empty() {
        format!("bad:{}", f.bad.join(","))
    } else if let Some(e) = err {
        e.to_string()
    } else if unknown {
        "unknown".into()
    } else if ret.len() > 1 {
        "rets".into()
    } else if !shape {
        "range".into()
    } else {
        "ok".into()
    };
    (Info {
        fp: f.has_fp,
        lw: ok && f.has_fp,
        delta,
        k: if minpop >= 0 && maxacc <= 0 { 0 } else { 8 },
        icd: icall_idx.iter().map(|i| icd[i]).collect(),
        cgs: guessed.iter().map(|(&i, &g)| (st[i].first_sub.clone(), g)).collect(),
        why,
        merge_at,
        entry_depths,
    }, fix)
}

/// sorted(glob(gen + '/*recomp_[0-9]*.c'))
fn source_files(gen: &str, prefix_any: bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(gen)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            let core = if prefix_any {
                match n.find("recomp_") {
                    Some(i) => &n[i..],
                    None => return false,
                }
            } else if n.starts_with("recomp_") {
                &n[..]
            } else {
                return false;
            };
            core.len() > 9 && core.as_bytes()[7].is_ascii_digit() && n.ends_with(".c")
        })
        .collect();
    v.sort_by(|a, b| a.file_name().unwrap().to_string_lossy().as_bytes().cmp(b.file_name().unwrap().to_string_lossy().as_bytes()));
    v
}

fn read_text(p: &Path) -> String {
    let b = fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// annotate.py strip
pub fn strip(gen: &str) {
    for p in source_files(gen, true) {
        let s = read_text(&p);
        if !s.contains("_LW(") {
            continue;
        }
        let t = strip_text(&s);
        if t != s {
            fs::write(&p, t).unwrap();
        }
    }
}

fn strip_text(s: &str) -> String {
    // RECOMP_ICALL_LW\(-?\d+, *  ->  RECOMP_ICALL(  ;  RECOMP_CALL_LW\(-?\d+, *(sub_X)\)  ->  RECOMP_CALL(\1)
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        for (pat, repl, needs_sub) in [("RECOMP_ICALL_LW(", "RECOMP_ICALL(", false), ("RECOMP_CALL_LW(", "RECOMP_CALL(", true)] {
            if s[i..].starts_with(pat) {
                let mut j = i + pat.len();
                if j < b.len() && b[j] == b'-' {
                    j += 1;
                }
                let d0 = j;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > d0 && j < b.len() && b[j] == b',' {
                    j += 1;
                    while j < b.len() && b[j] == b' ' {
                        j += 1;
                    }
                    if !needs_sub {
                        out.push_str(repl);
                        i = j;
                        break;
                    }
                    if s[j..].starts_with("sub_") && hex8(&s[j + 4..]).is_some() && s[j + 12..].starts_with(')') {
                        out.push_str(repl);
                        out.push_str(&s[j..j + 13]);
                        i = j + 13;
                        break;
                    }
                }
            }
        }
        if i < b.len() {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// analyze.py: {name: info} in first-seen order
pub fn analyze_all(gen: &str) -> Vec<(u32, Info)> {
    let files = source_files(gen, true);
    let mut irs: Vec<FuncIr> = Vec::new();
    for p in &files {
        let s = read_text(p);
        let heads = func_heads(&s);
        for (k, &(_, end, a)) in heads.iter().enumerate() {
            let stop = if k + 1 < heads.len() { heads[k + 1].0 } else { s.len() };
            irs.push(parse_func(a, &s[end..stop]));
        }
    }
    let nst: usize = irs.iter().map(|f| f.st.len()).sum();
    eprintln!("[*] lw: {} functions, {} statements kept", irs.len(), nst);
    let mut deltas: FxMap<u32, i32> = FxMap::default();
    let mut entry_d: FxMap<u32, i32> = FxMap::default();
    let mut info: Vec<(u32, Info)> = Vec::new();
    let mut pos: FxMap<u32, usize> = FxMap::default();
    for it in 0..20 {
        let mut changed = 0;
        for f in &irs {
            let r = analyze(f, &deltas, &entry_d);
            for &(x, dx) in &r.entry_depths {
                if entry_d.get(&x) != Some(&dx) {
                    entry_d.insert(x, dx);
                    changed += 1;
                }
            }
            if let Some(d) = r.delta {
                if deltas.get(&f.addr) != Some(&d) {
                    deltas.insert(f.addr, d);
                    changed += 1;
                }
            }
            match pos.get(&f.addr) {
                Some(&i) => info[i].1 = r,
                None => {
                    pos.insert(f.addr, info.len());
                    info.push((f.addr, r));
                }
            }
        }
        eprintln!("pass {it} known deltas {} changed {changed}", deltas.len());
        if changed == 0 {
            break;
        }
    }
    info
}

pub fn info_json(info: &[(u32, Info)]) -> String {
    let mut s = String::from("{");
    for (k, (a, r)) in info.iter().enumerate() {
        if k > 0 {
            s.push_str(", ");
        }
        let _ = write!(s, "\"sub_{a:08X}\": {{\"fp\": {}, \"lw\": {}, \"delta\": ", r.fp, r.lw);
        match r.delta {
            Some(d) => {
                let _ = write!(s, "{d}");
            }
            None => s.push_str("null"),
        }
        let _ = write!(s, ", \"k\": {}, \"icd\": [", r.k);
        for (j, v) in r.icd.iter().enumerate() {
            if j > 0 {
                s.push_str(", ");
            }
            let _ = write!(s, "{v}");
        }
        s.push_str("], \"cgs\": [");
        for (j, (n, v)) in r.cgs.iter().enumerate() {
            if j > 0 {
                s.push_str(", ");
            }
            s.push('[');
            crate::json::py_str(n, &mut s);
            let _ = write!(s, ", {v}]");
        }
        s.push_str("], \"why\": ");
        crate::json::py_str(&r.why, &mut s);
        // a merged group body's entries and their x87 depths (lift --merge-shared only: absent otherwise)
        if !r.entry_depths.is_empty() {
            s.push_str(", \"entry_depths\": [");
            for (j, (x, d)) in r.entry_depths.iter().enumerate() {
                if j > 0 {
                    s.push_str(", ");
                }
                let _ = write!(s, "[{x}, {d}]");
            }
            s.push(']');
        }
        s.push('}');
    }
    s.push('}');
    s
}

/// annotate.py apply
pub fn apply(gen: &str, info: &FxMap<u32, Info>) {
    let (mut nfiles, mut nsites) = (0, 0);
    for p in source_files(gen, true) {
        let s = read_text(&p);
        let heads = func_heads(&s);
        let mut parts = String::new();
        let mut last = 0;
        let mut changed = false;
        for (k, &(_, mend, a)) in heads.iter().enumerate() {
            let end = if k + 1 < heads.len() { heads[k + 1].0 } else { s.len() };
            let r = match info.get(&a) {
                Some(r) if r.lw && (!r.icd.is_empty() || !r.cgs.is_empty() || r.entry_depths.iter().any(|e| e.1 != 0)) => r,
                _ => continue,
            };
            let body = &s[mend..end];
            let mut body2 = String::with_capacity(body.len() + 64);
            let mut icd = r.icd.iter();
            let mut pos = 0;
            while let Some(q) = body[pos..].find("RECOMP_ICALL(") {
                body2.push_str(&body[pos..pos + q]);
                let _ = write!(body2, "RECOMP_ICALL_LW({}, ", icd.next().unwrap_or_else(|| panic!("icd short in sub_{a:08X}")));
                pos += q + "RECOMP_ICALL(".len();
            }
            body2.push_str(&body[pos..]);
            assert!(icd.next().is_none(), "icd long in sub_{a:08X}");
            for &(x, dx) in &r.entry_depths {
                if dx != 0 {
                    let pat = format!("if (_ge == 0x{x:08X}u) goto L_{x:08X};");
                    body2 = body2.replacen(&pat, &format!("if (_ge == 0x{x:08X}u) {{ NFS_LW_ENTRY_AT({dx}); goto L_{x:08X}; }}"), 1);
                    nsites += 1;
                }
            }
            for (callee, d) in &r.cgs {
                let pat = format!("RECOMP_CALL({callee})");
                let k = body2.find(&pat).unwrap_or_else(|| panic!("sub_{a:08X}: {callee}"));
                body2 = format!("{}RECOMP_CALL_LW({d}, {callee}){}", &body2[..k], &body2[k + pat.len()..]);
            }
            parts.push_str(&s[last..mend]);
            parts.push_str(&body2);
            last = end;
            changed = true;
            nsites += r.icd.len() + r.cgs.len();
        }
        if changed {
            parts.push_str(&s[last..]);
            fs::write(&p, parts).unwrap();
            nfiles += 1;
        }
    }
    eprintln!("annotated {nsites} call sites in {nfiles} files");
}

/// annotate.py header
pub fn header(gen: &str, info: &FxMap<u32, Info>, out: &str) {
    let mut names: std::collections::BTreeSet<u32> = info.keys().copied().collect();
    for p in source_files(gen, true) {
        let s = read_text(&p);
        names.extend(calls(&s));
        // RECOMP_CALL_LW\(-?\d+, *(sub_X)\)
        let b = s.as_bytes();
        let mut pos = 0;
        while let Some(q) = s[pos..].find("RECOMP_CALL_LW(") {
            let mut j = pos + q + 15;
            pos = j;
            if j < b.len() && b[j] == b'-' {
                j += 1;
            }
            let d0 = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > d0 && j < b.len() && b[j] == b',' {
                j += 1;
                while j < b.len() && b[j] == b' ' {
                    j += 1;
                }
                if s[j..].starts_with("sub_") {
                    if let Some(a) = hex8(&s[j + 4..]) {
                        if s[j + 12..].starts_with(')') {
                            names.insert(a);
                        }
                    }
                }
            }
        }
    }
    let mut o = String::from("/* generated by ports/r36s/lw/annotate.py header: do not edit */\n#pragma once\n");
    let mut n = 0;
    for a in names {
        let r = info.get(&a);
        let lw = r.map_or(false, |r| r.lw) as i32;
        n += lw;
        let d = r.and_then(|r| r.delta).unwrap_or(0);
        let k = r.map_or(8, |r| r.k);
        let _ = write!(o, "#define NFS_LW_0x{a:08X}u {lw}\n#define NFS_LWK_0x{a:08X}u {k}\n#define NFS_FPD_sub_{a:08X} ({d})\n");
    }
    fs::write(out, o).unwrap();
    eprintln!("functions in the scheme: {n}");
}

/// scripts/x87float.py
pub fn x87float(gen: &str, info: &FxMap<u32, Info>, ranges_path: &str) {
    let mut ranges: Vec<(u32, u32, bool)> = Vec::new();
    for line in fs::read_to_string(ranges_path).unwrap_or_default().lines() {
        let f: Vec<&str> = line.split('#').next().unwrap().split_whitespace().collect();
        if f.len() >= 2 {
            let h = |x: &str| u32::from_str_radix(x.trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap();
            ranges.push((h(f[0]), h(f[1]), f.len() > 2 && f[2] == "strict"));
        }
    }
    let xch = |t: &str| format!("do {{ {t} _t = _st[0]; _st[0] = _st[i]; _st[i] = _t; int64_t _ti = g_st_i64[0]; g_st_i64[0] = g_st_i64[i]; g_st_i64[i] = _ti; }} while (0)");
    let enter = format!("#undef NFS_LW_T\n#define NFS_LW_T float\n#undef _st\n#define _st (l_lw + l_fp_sp)\n#undef fp_xch\n#define fp_xch(i) {}\n", xch("float"));
    let leave = format!(
        "\n#undef NFS_LW_T\n#define NFS_LW_T double\n#undef _st\n#define _st (l_lwon ? l_lw + l_fp_sp : l_stw + l_fp_sp)\n#undef fp_xch\n#define fp_xch(i) {}\n\n",
        xch("double")
    );
    let (mut done, mut skipped) = (0, 0);
    for p in source_files(gen, false) {
        let text = read_text(&p);
        if text.contains("#define NFS_LW_T float") {
            continue;
        }
        let heads = func_heads(&text);
        let mut out = String::new();
        let mut last = 0;
        let mut changed = false;
        for (k, &(mstart, _, va)) in heads.iter().enumerate() {
            let where_ = ranges.iter().find(|r| r.0 <= va && va < r.1);
            let lw = info.get(&va).map_or(false, |r| r.lw);
            let w = match where_ {
                Some(w) if lw => w,
                _ => continue,
            };
            let end = if k + 1 < heads.len() { heads[k + 1].0 } else { text.len() };
            let body = &text[mstart..end];
            if body.contains("double*)") || (w.2 && (body.contains(": fild") || body.contains(": fist"))) {
                skipped += 1;
                continue;
            }
            let body = body.replace("(double)*(float*)", "*(float*)").replace("{ double _v = fp_pop();", "{ float _v = fp_pop();");
            let body = sqrtf(&body);
            out.push_str(&text[last..mstart]);
            out.push_str(&enter);
            out.push_str(body.trim_end_matches('\n'));
            out.push_str(&leave);
            last = end;
            changed = true;
            done += 1;
        }
        if changed {
            out.push_str(&text[last..]);
            fs::write(&p, out).unwrap();
        }
    }
    eprintln!("x87float: {done} functions in float, {skipped} left in double");
}

/// re.sub(r"\bsqrt\(_st\[", "sqrtf(_st[", body)
fn sqrtf(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 64);
    let mut pos = 0;
    let mut last = 0;
    while let Some(q) = s[pos..].find("sqrt(_st[") {
        let at = pos + q;
        let wb = at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_');
        if wb {
            out.push_str(&s[last..at]);
            out.push_str("sqrtf(_st[");
            last = at + 9;
        }
        pos = at + 9;
    }
    out.push_str(&s[last..]);
    out
}

/// lw.ps1: strip, analyze, apply, header, then x87float
pub fn run(gen: &str, x87_ranges: &str) {
    strip(gen);
    let info = analyze_all(gen);
    let path = Path::new(gen).join("nfs_lw_info.json");
    fs::write(&path, info_json(&info)).unwrap();
    let map: FxMap<u32, Info> = info.into_iter().collect();
    apply(gen, &map);
    header(gen, &map, &Path::new(gen).join("nfs_lw.h").to_string_lossy());
    x87float(gen, &map, x87_ranges);
}

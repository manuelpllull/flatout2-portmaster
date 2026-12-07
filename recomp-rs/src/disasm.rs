//! Port of pcrecomp tools/disasm/disasm32.py (Disassembler.find_functions and the passes it runs),
//! as patched by patches/pcrecomp/0001-disasm32-lean-catalog-discovery.patch: the catalog path, which
//! keeps no capstone operands. Output (the catalog) is byte-identical to the Python.
//!
//! Every comment that explains *why* something is done lives in disasm32.py; this file only notes
//! where Python semantics needed care (slicing, set order, short reads).

use crate::cs::{Decoder, OP_IMM, OP_MEM};
use crate::fx::{FxMap, FxSet};
use crate::pe::{Pe, Section};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub const SCAN_WINDOW: u32 = 8192;

const F_CALL: u8 = 1;
const F_RET: u8 = 2;
const F_COND: u8 = 4;
const F_JMP: u8 = 8;
const F_INT3: u8 = 16;

/// disasm32.LiteInsn
#[derive(Clone, Copy, Debug)]
pub struct Lite {
    pub address: u32,
    pub size: u8,
    pub flags: u8,
    /// operand 0 as an immediate, & 0xFFFFFFFF (a jcc's op_str is this value in hex)
    pub target: Option<u32>,
    /// operand 0 as memory: (scale, index register, disp & 0xFFFFFFFF)
    pub mem0: Option<(u8, u16, u32)>,
    /// every immediate operand, & 0xFFFFFFFF (at most 2 in x86-32)
    pub imms: [u32; 2],
    pub n_imms: u8,
}

impl Lite {
    #[inline]
    pub fn is_call(&self) -> bool {
        self.flags & F_CALL != 0
    }
    #[inline]
    pub fn is_ret(&self) -> bool {
        self.flags & F_RET != 0
    }
    #[inline]
    pub fn is_cond_jump(&self) -> bool {
        self.flags & F_COND != 0
    }
    #[inline]
    pub fn is_uncond_jump(&self) -> bool {
        self.flags & F_JMP != 0
    }
    #[inline]
    pub fn is_jump(&self) -> bool {
        self.flags & (F_COND | F_JMP) != 0
    }
    #[inline]
    pub fn is_terminator(&self) -> bool {
        self.flags & (F_RET | F_COND | F_JMP) != 0
    }
    #[inline]
    pub fn is_int3(&self) -> bool {
        self.flags & F_INT3 != 0
    }
    #[inline]
    pub fn end(&self) -> u32 {
        self.address.wrapping_add(self.size as u32)
    }
    pub fn imms(&self) -> &[u32] {
        &self.imms[..self.n_imms as usize]
    }
}

pub fn is_cond_mnemonic(m: &str) -> bool {
    matches!(
        m,
        "je" | "jne" | "jz" | "jnz" | "ja" | "jae" | "jb" | "jbe" | "jg" | "jge" | "jl" | "jle" | "js" | "jns"
            | "jo" | "jno" | "jp" | "jnp" | "jcxz" | "jecxz" | "loop" | "loope" | "loopz" | "loopne" | "loopnz"
    )
}

fn mnemonic_flags(m: &str) -> u8 {
    match m {
        "call" => F_CALL,
        "ret" | "retn" | "retf" => F_RET,
        "jmp" => F_JMP,
        "int3" => F_INT3,
        _ if is_cond_mnemonic(m) => F_COND,
        _ => 0,
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Block {
    pub start: u32,
    pub end: u32,
    pub succ: Vec<u32>,
    pub is_exit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Start,
    Alias,
}

pub struct Func {
    pub address: u32,
    pub end: i64,
    pub size: i64,
    /// in address order (Python: dict filled from sorted leaders)
    pub blocks: Vec<Rc<Block>>,
    pub calls_to: FxSet<u32>,
    pub jump_targets: FxSet<u32>,
    pub is_thunk: bool,
    pub kind: Kind,
}

struct CodeSec {
    start: i64,
    end: i64,
    adj: i64,
}

pub struct Disassembler<'a> {
    pub pe: &'a Pe,
    md: Decoder,
    probe_md: Decoder,
    plain_md: Decoder,
    code: Vec<CodeSec>,
    /// instruction cache: dense over the code sections (0 = not decoded, 1 = no instruction, n + 2 = arena[n])
    lo: u32,
    dense: Vec<u32>,
    arena: Vec<Lite>,
    icache: FxMap<u32, Option<Lite>>,
    /// blocks whose instructions add_func already marked covered / interior / owned
    applied: FxSet<usize>,
    /// per block: jmp/call targets, and the immediates of other instructions (the two harvests)
    harvest: FxMap<usize, (Box<[u32]>, Box<[u32]>)>,
    bcache: FxMap<Rc<Block>, ()>,
}

/// Python bytes slice data[off:off+size] (size may be <= 0: empty).
fn py_slice(data: &[u8], off: i64, size: i64) -> &[u8] {
    if size <= 0 || off < 0 || off as usize >= data.len() {
        return &[];
    }
    let o = off as usize;
    let e = (off + size).min(data.len() as i64) as usize;
    &data[o..e]
}

impl<'a> Disassembler<'a> {
    pub fn new(pe: &'a Pe) -> Self {
        let base = pe.image_base as i64;
        let code: Vec<CodeSec> = pe
            .sections
            .iter()
            .filter(|s| s.is_code() && s.name != ".bind")
            .map(|s| CodeSec {
                start: s.virtual_address as i64 + base,
                end: s.virtual_address as i64 + base + s.raw_size as i64,
                adj: s.raw_offset as i64 - (s.virtual_address as i64 + base),
            })
            .collect();
        let lo = code.iter().map(|c: &CodeSec| c.start).min().unwrap_or(0) as u32;
        let hi = code.iter().map(|c: &CodeSec| c.end).max().unwrap_or(0) as u32;
        Disassembler {
            pe,
            md: Decoder::new(true),
            probe_md: Decoder::new(false),
            plain_md: Decoder::new(false),
            code,
            lo,
            dense: vec![0; (hi - lo) as usize],
            arena: Vec::new(),
            icache: FxMap::default(),
            applied: FxSet::default(),
            harvest: FxMap::default(),
            bcache: FxMap::default(),
        }
    }

    pub fn code_section_bounds(&self, va: i64) -> Option<(i64, i64)> {
        self.code.iter().find(|c| c.start <= va && va < c.end).map(|c| (c.start, c.end))
    }

    #[inline]
    pub fn is_code_address(&self, va: i64) -> bool {
        self.code.iter().any(|c| c.start <= va && va < c.end)
    }

    /// Disassembler.read_bytes: None outside every section; may be short (or empty) near the file's end.
    pub fn read_bytes(&self, va: i64, size: i64) -> Option<&'a [u8]> {
        let data: &'a [u8] = &self.pe.data;
        for c in &self.code {
            if c.start <= va && va < c.end {
                return Some(py_slice(data, va + c.adj, size));
            }
        }
        let rva = va - self.pe.image_base as i64;
        for s in &self.pe.sections {
            let lo = s.virtual_address as i64;
            if lo <= rva && rva < lo + s.raw_size as i64 {
                return Some(py_slice(data, s.raw_offset as i64 + (rva - lo), size));
            }
        }
        None
    }

    /// The (cached) instruction at `a`, decoded from read_bytes(a, 16).
    fn lite_at(&mut self, a: u32) -> Option<Lite> {
        let di = a.wrapping_sub(self.lo) as usize;
        if di < self.dense.len() {
            match self.dense[di] {
                0 => {}
                1 => return None,
                n => return Some(self.arena[n as usize - 2]),
            }
        } else if let Some(x) = self.icache.get(&a) {
            return *x;
        }
        let one = self.read_bytes(a as i64, 16).unwrap_or(&[]);
        let got = if one.is_empty() {
            None
        } else {
            self.md.one(one, a, |i| {
                let m = i.mnemonic();
                let flags = mnemonic_flags(m);
                let ops = i.ops();
                let mut l = Lite {
                    address: i.address(),
                    size: i.size() as u8,
                    flags,
                    target: None,
                    mem0: None,
                    imms: [0; 2],
                    n_imms: 0,
                };
                if let Some(o) = ops.first() {
                    if o.kind == OP_IMM {
                        l.target = Some((o.imm as u64 & 0xFFFF_FFFF) as u32);
                    } else if o.kind == OP_MEM {
                        l.mem0 = Some((o.scale as u8, o.index as u16, (o.disp as u64 & 0xFFFF_FFFF) as u32));
                    }
                }
                for o in &ops {
                    if o.kind == OP_IMM {
                        assert!((l.n_imms as usize) < 2, "more than 2 immediates");
                        l.imms[l.n_imms as usize] = (o.imm as u64 & 0xFFFF_FFFF) as u32;
                        l.n_imms += 1;
                    }
                }
                if flags & F_COND != 0 {
                    // the jcc's op_str is its target in hex; interior_starts reads it from `target`
                    debug_assert!(l.target.map_or(true, |t| i.op_str() == format!("0x{t:x}")));
                }
                l
            })
        };
        if di < self.dense.len() {
            self.dense[di] = match got {
                None => 1,
                Some(l) => {
                    self.arena.push(l);
                    self.arena.len() as u32 + 1
                }
            };
        } else {
            self.icache.insert(a, got);
        }
        got
    }

    /// disassemble_at(va, max_bytes) in lean mode: the instructions from va that fit the window.
    /// Calls `f` for each; `f` returns false to stop. Returns true when the window was exhausted
    /// (Python's for-else branch runs then).
    fn walk<F: FnMut(&mut Self, Lite) -> bool>(&mut self, va: u32, max_bytes: u32, mut f: F) -> bool {
        let data = match self.read_bytes(va as i64, max_bytes as i64) {
            Some(d) => d,
            None => return true,
        };
        let end = va as i64 + data.len() as i64;
        let mut a = va as i64;
        while a < end {
            let ins = match self.lite_at(a as u32) {
                Some(i) => i,
                None => return true,
            };
            if a + ins.size as i64 > end {
                return true;
            }
            if !f(self, ins) {
                return false;
            }
            a += ins.size as i64;
        }
        true
    }

    /// The instructions of a block (pass 2 decodes them in sequence from its start to its end).
    pub fn block_insns(&mut self, b: &Block) -> Vec<Lite> {
        let mut out = Vec::new();
        let mut a = b.start;
        while a < b.end {
            let i = self.lite_at(a).expect("block instruction");
            out.push(i);
            a = i.end();
        }
        out
    }

    fn jump_table_targets(&self, ins: &Lite) -> Vec<u32> {
        match ins.mem0 {
            Some((4, index, disp)) if index != 0 => {
                table_entries(|va, n| self.read_bytes(va, n), disp as i64, |v| self.is_code_address(v), 256)
            }
            _ => vec![],
        }
    }

    pub fn disassemble_function(&mut self, start_va: u32) -> Option<Func> {
        if !self.is_code_address(start_va as i64) {
            return None;
        }
        let mut func = Func {
            address: start_va,
            end: 0,
            size: 0,
            blocks: Vec::new(),
            calls_to: FxSet::default(),
            jump_targets: FxSet::default(),
            is_thunk: false,
            kind: Kind::Start,
        };
        let mut visited: FxSet<u32> = FxSet::default();
        let mut work = vec![start_va];
        let mut leaders: FxSet<u32> = FxSet::default();
        leaders.insert(start_va);
        let sv = start_va as i64;

        while let Some(addr) = work.pop() {
            if visited.contains(&addr) || !self.is_code_address(addr as i64) {
                continue;
            }
            visited.insert(addr);
            let mut last: Option<Lite> = None;
            let exhausted = self.walk(addr, SCAN_WINDOW, |me, insn| {
                last = Some(insn);
                if insn.is_call() {
                    if let Some(t) = insn.target {
                        if t != 0 && me.is_code_address(t as i64) {
                            func.calls_to.insert(t);
                        }
                    }
                    return true;
                }
                if insn.is_cond_jump() {
                    if let Some(t) = insn.target {
                        if t != 0 && me.is_code_address(t as i64) && (t as i64 - sv).abs() < 0x100000 {
                            leaders.insert(t);
                            if !visited.contains(&t) {
                                work.push(t);
                            }
                        }
                    }
                    let ft = insn.end();
                    leaders.insert(ft);
                    if !visited.contains(&ft) {
                        work.push(ft);
                    }
                    return false;
                }
                if insn.is_uncond_jump() {
                    match insn.target {
                        Some(t) if t != 0 && me.is_code_address(t as i64) => {
                            if (t as i64 - sv).abs() < 0x100000 {
                                leaders.insert(t);
                                if !visited.contains(&t) {
                                    work.push(t);
                                }
                            }
                        }
                        None => {
                            for t in me.jump_table_targets(&insn) {
                                func.jump_targets.insert(t);
                            }
                            for &arm in func.jump_targets.iter() {
                                leaders.insert(arm);
                                if !visited.contains(&arm) {
                                    work.push(arm);
                                }
                            }
                        }
                        _ => {}
                    }
                    return false;
                }
                if insn.is_ret() || insn.is_int3() {
                    return false;
                }
                true
            });
            if exhausted {
                if let Some(l) = last {
                    let e = l.end();
                    if !visited.contains(&e) {
                        leaders.insert(e);
                        work.push(e);
                    }
                }
            }
        }

        let mut all: Vec<u32> = leaders.iter().copied().collect();
        all.sort_unstable();
        for leader in all {
            if !self.is_code_address(leader as i64) {
                continue;
            }
            let mut end = leader;
            let mut n = 0usize;
            let mut succ: Vec<u32> = Vec::new();
            let mut is_exit = false;
            self.walk(leader, SCAN_WINDOW, |_, insn| {
                if insn.address != leader && leaders.contains(&insn.address) {
                    succ.push(insn.address);
                    return false;
                }
                n += 1;
                end = insn.end();
                if insn.is_ret() {
                    is_exit = true;
                    return false;
                }
                if insn.is_cond_jump() {
                    if let Some(t) = insn.target {
                        if t != 0 {
                            succ.push(t);
                        }
                    }
                    succ.push(insn.end());
                    return false;
                }
                if insn.is_uncond_jump() {
                    if let Some(t) = insn.target {
                        if t != 0 {
                            succ.push(t);
                        }
                    }
                    return false;
                }
                if insn.is_int3() {
                    is_exit = true;
                    return false;
                }
                true
            });
            if n > 0 {
                let b = Block { start: leader, end, succ, is_exit };
                let shared = match self.bcache.get_key_value(&b) {
                    Some((k, _)) => k.clone(),
                    None => {
                        let r = Rc::new(b);
                        self.bcache.insert(r.clone(), ());
                        r
                    }
                };
                func.blocks.push(shared);
            }
        }
        if !func.blocks.is_empty() {
            func.end = func.blocks.iter().map(|b| b.end as i64).max().unwrap();
            func.size = func.end - func.address as i64;
        }
        Some(func)
    }

    pub fn find_branch_targets(&self, start: u32, end: u32) -> FxSet<u32> {
        let mut out = FxSet::default();
        let data = match self.read_bytes(start as i64, end as i64 - start as i64) {
            Some(d) => d,
            None => return out,
        };
        let mut off: i64 = 0;
        while off < data.len() as i64 - 5 {
            let o = off as usize;
            if data[o] == 0xE8 || data[o] == 0xE9 {
                let rel = i32::from_le_bytes([data[o + 1], data[o + 2], data[o + 3], data[o + 4]]) as i64;
                let t = ((start as i64 + off + 5 + rel) as u64 & 0xFFFF_FFFF) as u32;
                if self.is_code_address(t as i64) {
                    out.insert(t);
                }
                off += 5;
            } else {
                off += 1;
            }
        }
        out
    }

    pub fn past_padding(&self, va: u32) -> u32 {
        if va & 15 == 0 {
            return va;
        }
        let nxt = (va + 15) & !15;
        let need = (nxt - va + 8) as usize;
        let pad = match self.read_bytes(va as i64, need as i64) {
            Some(p) if p.len() == need => p,
            _ => return va,
        };
        let behind: &[u8] = if va as i64 - 7 >= self.pe.image_base as i64 {
            self.read_bytes(va as i64 - 7, 7).unwrap_or(&[])
        } else {
            &[]
        };
        let mut lea = !behind.is_empty() && MASM_FILL.iter().any(|f| behind.ends_with(f));
        let end = (nxt - va) as usize;
        let (mut p, mut masm) = (0usize, lea);
        while p < end {
            if pad[p] == 0x90 || pad[p] == 0xCC {
                p += 1;
                lea = false;
                continue;
            }
            if let Some(f) = MASM_FILL.iter().find(|f| pad[p..].starts_with(f)) {
                p += f.len();
                lea = true;
                masm = true;
                continue;
            }
            if lea && pad[p..].starts_with(b"\x8B\xFF") {
                p += 2;
                lea = false;
                continue;
            }
            return va;
        }
        if p != end || pad[end] == 0x90 || pad[end] == 0xCC || MASM_FILL.iter().any(|f| pad[end..].starts_with(f)) {
            return va;
        }
        if masm && &pad[end..end + 3] != b"\x55\x8B\xEC" {
            return va;
        }
        nxt
    }

    pub fn probes_as_function_body(&mut self, va: u32) -> bool {
        let window: i64 = 4096;
        let (_, sec_end) = match self.code_section_bounds(va as i64) {
            Some(b) => b,
            None => return false,
        };
        let size = window.min(sec_end - va as i64);
        let data = match self.read_bytes(va as i64, size) {
            Some(d) if !d.is_empty() => d,
            _ => return false,
        };
        let mut end = va as i64;
        let mut hit = false;
        self.probe_md.each(data, va, |i| {
            let m = i.mnemonic();
            if matches!(m, "ret" | "retn" | "retf" | "jmp") {
                hit = true;
                return false;
            }
            end = i.address() as i64 + i.size() as i64;
            true
        });
        if hit {
            return true;
        }
        if end < va as i64 + size - 15 {
            return false;
        }
        (va as i64 + size) < sec_end
    }

    fn find_data_code_pointers(
        &mut self,
        code_start: u32,
        code_end: u32,
        covered: &FxSet<u32>,
        queued: &FxSet<u32>,
        interior: &[u8],
    ) -> FxSet<u32> {
        let mut found = FxSet::default();
        let (mut probed, mut rejected, mut mid) = (0u64, 0u64, 0u64);
        let secs: Vec<Section> = self.pe.sections.clone();
        for s in secs.iter() {
            if s.is_code() {
                continue;
            }
            let base = self.pe.image_base as i64 + s.virtual_address as i64;
            let data = match self.read_bytes(base, s.raw_size as i64) {
                Some(d) if !d.is_empty() => d,
                _ => continue,
            };
            if data.len() < 4 {
                continue;
            }
            for off in 0..data.len() - 3 {
                let va = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
                if !(code_start <= va && va < code_end) {
                    continue;
                }
                if covered.contains(&va) || queued.contains(&va) || found.contains(&va) {
                    continue;
                }
                if interior[(va - code_start) as usize] != 0 {
                    mid += 1;
                    continue;
                }
                probed += 1;
                if !self.probes_as_function_body(va) {
                    rejected += 1;
                    continue;
                }
                found.insert(va);
            }
        }
        if probed > 0 || mid > 0 {
            eprintln!(
                "[*] Data scan: probed {probed} pointer targets, rejected {rejected} that do not decode as code and {mid} that land inside an instruction"
            );
        }
        found
    }

    /// find_functions(..., release_operands=True)
    pub fn find_functions(&mut self, code_start: u32, code_end: u32, seeds: &BTreeSet<u32>) -> BTreeMap<u32, Func> {
        let cs = code_start;
        eprintln!("[*] Scanning for call targets in 0x{code_start:08X}-0x{code_end:08X}...");
        let call_targets = self.find_branch_targets(code_start, code_end);
        eprintln!("[*] Found {} potential call targets", call_targets.len());
        let data = self.read_bytes(code_start as i64, code_end as i64 - code_start as i64).unwrap_or(&[]);
        let prologue = if data.is_empty() { FxSet::default() } else { prologue_starts(data, code_start) };
        eprintln!("[*] Found {} prologue patterns", prologue.len());
        let mut all: FxSet<u32> = call_targets;
        all.extend(prologue.iter().copied());
        all.extend(seeds.iter().copied());
        all.retain(|&t| code_start <= t && t < code_end);
        eprintln!("[*] Total unique function candidates: {}", all.len());

        let mut functions: BTreeMap<u32, Func> = BTreeMap::new();
        let mut covered: FxSet<u32> = FxSet::default();
        let mut interior = vec![0u8; (code_end - code_start) as usize];
        let mut owner: FxMap<u32, u32> = FxMap::default();
        let mut alias_entries: FxSet<u32> = FxSet::default();
        let mut weak: FxSet<u32> = FxSet::default();
        let mut queue: Vec<u32> = all.iter().copied().collect();
        let mut queued: FxSet<u32> = all;

        let mut round_no = 0;
        let mut data_scanned = false;
        loop {
            while !queue.is_empty() {
                round_no += 1;
                let mut sorted = std::mem::take(&mut queue);
                sorted.sort_unstable();
                if round_no == 1 {
                    eprintln!("[*] Disassembling {} initial candidates...", sorted.len());
                } else {
                    eprintln!("[*] Discovery round {round_no}: {} new jmp/call targets...", sorted.len());
                }
                let mut new_funcs: Vec<u32> = Vec::new();
                for addr in sorted {
                    if functions.contains_key(&addr) {
                        continue;
                    }
                    let kind = if alias_entries.contains(&addr) { Kind::Alias } else { Kind::Start };
                    if self.add_func(addr, kind, &mut functions, &mut queue, &mut queued, &mut covered, &mut owner, &mut interior, cs, code_end) {
                        new_funcs.push(addr);
                    }
                }
                // harvest 1: jmp/call immediates
                for &fa in &new_funcs {
                    let blocks: Vec<Rc<Block>> = functions[&fa].blocks.clone();
                    for b in &blocks {
                        let key = self.harvest_lists(b);
                        let list = self.harvest[&key].0.clone();
                        for &tgt in list.iter() {
                            if queued.contains(&tgt) || !self.is_code_address(tgt as i64) {
                                continue;
                            }
                            if covered.contains(&tgt) {
                                if functions.contains_key(&tgt) || owner.get(&tgt) == Some(&fa) {
                                    continue;
                                }
                                alias_entries.insert(tgt);
                            }
                            queued.insert(tgt);
                            queue.push(tgt);
                        }
                    }
                }
                // harvest 2: callbacks named by an immediate
                for &fa in &new_funcs {
                    let blocks: Vec<Rc<Block>> = functions[&fa].blocks.clone();
                    for b in &blocks {
                        let key = self.harvest_lists(b);
                        let list = self.harvest[&key].1.clone();
                        {
                            for &tgt in list.iter() {
                                if queued.contains(&tgt) || functions.contains_key(&tgt) {
                                    continue;
                                }
                                if !self.is_code_address(tgt as i64) {
                                    continue;
                                }
                                if covered.contains(&tgt) {
                                    alias_entries.insert(tgt);
                                }
                                queued.insert(tgt);
                                weak.insert(tgt);
                                queue.push(tgt);
                            }
                        }
                    }
                }
            }
            if data_scanned {
                break;
            }
            data_scanned = true;
            let ptrs = self.find_data_code_pointers(code_start, code_end, &covered, &queued, &interior);
            if ptrs.is_empty() {
                break;
            }
            eprintln!("[*] Data scan: {} functions reachable only via data pointers...", ptrs.len());
            queued.extend(ptrs.iter().copied());
            weak.extend(ptrs.iter().copied());
            queue = ptrs.into_iter().collect();
            queue.sort_unstable();
        }
        eprintln!("[*] Successfully disassembled {} functions ({round_no} discovery rounds)", functions.len());

        let tp = std::time::Instant::now();
        eprintln!("[t] discovery loop done");
        let mut sizes: BTreeMap<u32, i64> = functions.iter().map(|(&a, f)| (a, f.size)).collect();
        let mut callers: FxMap<u32, Vec<u32>> = FxMap::default();
        for (&a, f) in &functions {
            for &t in &f.calls_to {
                callers.entry(t).or_default().push(a);
            }
        }
        let weak_live: FxSet<u32> = weak.iter().copied().filter(|a| sizes.contains_key(a)).collect();
        drop_mid_instruction_entries(self, &mut sizes, code_start, code_end, &callers, &weak_live);
        functions.retain(|a, _| sizes.contains_key(a));
        eprintln!("[t] drop_mid {:.1}s", tp.elapsed().as_secs_f64());

        let pad: Vec<u32> = functions
            .keys()
            .copied()
            .filter(|a| !callers.contains_key(a) && !seeds.contains(a) && self.read_bytes(*a as i64, 1) == Some(&[0xCC][..]))
            .collect();
        for a in &pad {
            functions.remove(a);
        }
        if !pad.is_empty() {
            eprintln!("[*] Dropped {} entries that start in int3 padding", pad.len());
        }

        let mut protected: FxSet<u32> = callers.keys().copied().collect();
        protected.extend(seeds.iter().copied());
        let inner = interior_starts(self, &functions, &protected, &weak);
        let eh: FxSet<u32> = eh_entries(self, code_start, code_end)
            .into_iter()
            .filter(|a| functions.get(a).map_or(false, |f| f.kind == Kind::Start) && !seeds.contains(a))
            .collect();
        for a in inner.iter().chain(eh.iter()) {
            functions.get_mut(a).unwrap().kind = Kind::Alias;
        }
        if !inner.is_empty() {
            eprintln!("[*] {} scan candidates are labels inside another body: aliases", inner.len());
        }

        eprintln!("[t] interior/eh {:.1}s", tp.elapsed().as_secs_f64());
        let moved = clamp_extents(&mut functions, code_end);
        if moved > 0 {
            eprintln!("[*] Clamped {moved} function extents to the next function start");
        }

        let mut sizes: BTreeMap<u32, i64> = functions.iter().map(|(&a, f)| (a, f.size)).collect();
        let mut added: BTreeSet<u32> = BTreeSet::new();
        close_dispatch_targets(self, &mut sizes, code_start, code_end, &mut added, &interior);
        eprintln!("[t] close_dispatch {:.1}s", tp.elapsed().as_secs_f64());
        for t in added {
            let (mut dq, mut qd) = (Vec::new(), FxSet::default());
            if self.add_func(t, Kind::Alias, &mut functions, &mut dq, &mut qd, &mut covered, &mut owner, &mut interior, cs, code_end) {
                let f = functions.get_mut(&t).unwrap();
                f.size = sizes[&t];
                f.end = t as i64 + sizes[&t];
            }
        }
        functions
    }

    /// The two harvest lists of a block, in instruction order (computed once per shared block).
    fn harvest_lists(&mut self, b: &Rc<Block>) -> usize {
        let key = Rc::as_ptr(b) as usize;
        if !self.harvest.contains_key(&key) {
            let (mut br, mut im) = (Vec::new(), Vec::new());
            for ins in self.block_insns(b) {
                if ins.is_uncond_jump() || ins.is_call() {
                    if let Some(t) = ins.target {
                        br.push(t);
                    }
                }
                if !(ins.is_call() || ins.is_jump()) {
                    im.extend_from_slice(ins.imms());
                }
            }
            self.harvest.insert(key, (br.into_boxed_slice(), im.into_boxed_slice()));
        }
        key
    }

    #[allow(clippy::too_many_arguments)]
    fn add_func(
        &mut self,
        addr: u32,
        kind: Kind,
        functions: &mut BTreeMap<u32, Func>,
        queue: &mut Vec<u32>,
        queued: &mut FxSet<u32>,
        covered: &mut FxSet<u32>,
        owner: &mut FxMap<u32, u32>,
        interior: &mut [u8],
        code_start: u32,
        code_end: u32,
    ) -> bool {
        let real = self.past_padding(addr);
        if real != addr {
            if queued.insert(real) {
                queue.push(real);
            }
            return false;
        }
        let mut func = match self.disassemble_function(addr) {
            Some(f) if !f.blocks.is_empty() => f,
            _ => return false,
        };
        func.kind = kind;
        if func.blocks.len() == 1 {
            let b = func.blocks[0].clone();
            let ins = self.block_insns(&b);
            if ins.len() == 1 && ins[0].is_uncond_jump() {
                func.is_thunk = true;
            }
        }
        let blocks = func.blocks.clone();
        functions.insert(addr, func);
        for b in &blocks {
            // a shared block marks the same instructions for every function holding it; the first
            // function to add it owns them (owner.setdefault), so later ones have nothing to change
            if !self.applied.insert(Rc::as_ptr(b) as usize) {
                continue;
            }
            for ins in self.block_insns(b) {
                covered.insert(ins.address);
                owner.entry(ins.address).or_insert(addr);
                for k in ins.address as u64 + 1..ins.address as u64 + ins.size as u64 {
                    if code_start as u64 <= k && k < code_end as u64 {
                        interior[(k - code_start as u64) as usize] = 1;
                    }
                }
            }
        }
        true
    }
}

pub const MASM_FILL: [&[u8]; 4] = [b"\x8D\xA4\x24\x00\x00\x00\x00", b"\x8D\x9B\x00\x00\x00\x00", b"\x8D\x64\x24\x00", b"\x8D\x49\x00"];

pub fn prologue_starts(data: &[u8], code_start: u32) -> FxSet<u32> {
    let mut found = FxSet::default();
    let pat = b"\x55\x8B\xEC";
    if data.len() < 3 {
        return found;
    }
    for at in 0..data.len() - 2 {
        if &data[at..at + 3] == pat {
            let hot = at >= 2 && &data[at - 2..at] == b"\x8B\xFF";
            found.insert(code_start + at as u32 - if hot { 2 } else { 0 });
        }
    }
    found
}

/// disasm32.table_entries
pub fn table_entries<'b, R: Fn(i64, i64) -> Option<&'b [u8]>, C: Fn(i64) -> bool>(
    read: R,
    table: i64,
    is_code: C,
    limit: i64,
) -> Vec<u32> {
    let mut out = Vec::new();
    let mut misses = 0;
    for k in 0..limit {
        let raw = match read(table + k * 4, 4) {
            Some(r) if r.len() >= 4 => r,
            _ => break,
        };
        let t = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        if is_code(t as i64) {
            out.push(t);
            misses = 0;
            continue;
        }
        misses += 1;
        if !out.is_empty() && misses >= 2 {
            break;
        }
        if out.is_empty() && misses >= 4 {
            break;
        }
    }
    out
}

/// `dword ptr [\w+*4 + (0x[0-9a-f]+)]$`, searched in an op_str
pub fn table_jmp(op: &str) -> Option<i64> {
    let s = op.strip_suffix(']')?;
    let k = s.rfind(" + 0x")?;
    let hex = &s[k + 5..];
    if hex.is_empty() || !hex.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
        return None;
    }
    let left = s[..k].strip_suffix("*4")?;
    let lb = left.rfind('[')?;
    let w = &left[lb + 1..];
    if w.is_empty() || !w.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return None;
    }
    if !left[..lb].ends_with("dword ptr ") {
        return None;
    }
    i64::from_str_radix(hex, 16).ok()
}

fn eh_entries(d: &Disassembler, code_start: u32, code_end: u32) -> FxSet<u32> {
    let text = d.read_bytes(code_start as i64, code_end as i64 - code_start as i64).unwrap_or(&[]);
    let dword = |va: i64| -> i64 {
        match d.read_bytes(va, 4) {
            Some(r) if r.len() == 4 => u32::from_le_bytes([r[0], r[1], r[2], r[3]]) as i64,
            _ => 0,
        }
    };
    let mut out = FxSet::default();
    let mut p = 0usize;
    while p + 6 <= text.len() {
        if text[p] == 0xB8 && text[p + 5] == 0xE9 {
            let fi = u32::from_le_bytes([text[p + 1], text[p + 2], text[p + 3], text[p + 4]]) as i64;
            let m = p;
            p += 6; // non-overlapping, like re.finditer
            let magic = dword(fi);
            if !(0x19930520..=0x19930522).contains(&magic) {
                continue;
            }
            out.insert(code_start + m as u32);
            let (max_state, unwind, n_try, tries) = (dword(fi + 4), dword(fi + 8), dword(fi + 12), dword(fi + 16));
            let mut acts: Vec<i64> = (0..max_state.min(4096)).map(|k| dword(unwind + 8 * k + 4)).collect();
            for t in 0..n_try.min(256) {
                let (n_catch, catches) = (dword(tries + 20 * t + 12), dword(tries + 20 * t + 16));
                acts.extend((0..n_catch.min(64)).map(|c| dword(catches + 16 * c + 12)));
            }
            for a in acts {
                if code_start as i64 <= a && a < code_end as i64 {
                    out.insert(a as u32);
                }
            }
        } else {
            p += 1;
        }
    }
    out
}

fn interior_starts(d: &mut Disassembler, functions: &BTreeMap<u32, Func>, protected: &FxSet<u32>, weak: &FxSet<u32>) -> FxSet<u32> {
    let arms: FxSet<u32> = functions.iter().filter(|(a, f)| f.kind == Kind::Start && !protected.contains(a)).map(|(&a, _)| a).collect();
    let cands: FxSet<u32> = arms.iter().copied().filter(|a| !weak.contains(a)).collect();
    let mut inner = FxSet::default();
    for (&a, f) in functions {
        for &t in &f.jump_targets {
            if t != a && arms.contains(&t) {
                inner.insert(t);
            }
        }
        let mut ins: Vec<Lite> = Vec::new();
        for b in &f.blocks {
            ins.extend(d.block_insns(b));
        }
        ins.sort_by_key(|i| i.address); // stable, like sorted()
        for w in ins.windows(2) {
            let (prev, nxt) = (w[0], w[1]);
            if nxt.address != a
                && cands.contains(&nxt.address)
                && prev.address as u64 + prev.size as u64 == nxt.address as u64
                && !(prev.is_terminator() || prev.is_call() || prev.is_int3())
            {
                inner.insert(nxt.address);
            }
        }
        for i in &ins {
            if i.is_cond_jump() {
                if let Some(t) = i.target {
                    if t != a && cands.contains(&t) {
                        inner.insert(t);
                    }
                }
            }
        }
    }
    inner
}

/// The body walk of drop_mid_instruction_entries: (address, size) of each instruction.
fn body_instructions(d: &mut Disassembler, addr: u32, code_start: u32, code_end: u32) -> Vec<(u32, u32)> {
    const WINDOW: i64 = 0x2000;
    const REACH: i64 = 0x10000;
    let mut out = Vec::new();
    let mut pending: Vec<i64> = vec![addr as i64];
    let mut seen: FxSet<i64> = FxSet::default();
    let mut n = 0usize;
    let (ce, a0) = (code_end as i64, addr as i64);
    let _ = code_start;
    while n < 8192 {
        let mut va = match pending.pop() {
            Some(v) => Some(v),
            None => break,
        };
        while let Some(v) = va {
            if n >= 8192 || seen.contains(&v) {
                break;
            }
            seen.insert(v);
            let code = match d.read_bytes(v, WINDOW.min(ce - v)) {
                Some(c) if !c.is_empty() => c,
                _ => break,
            };
            let mut advanced = false;
            let mut next: Option<i64> = Some(v);
            let mut stop_outer = false;
            let mut arms_found: Vec<i64> = Vec::new();
            let mut cur = v;
            d.plain_md.each(code, v as u32, |ins| {
                advanced = true;
                n += 1;
                cur = ins.address() as i64 + ins.size() as i64;
                next = Some(cur);
                out.push((ins.address(), ins.size()));
                let mn = ins.mnemonic();
                let m = mn.split_whitespace().last().unwrap_or("");
                if matches!(m, "ret" | "retn" | "retf" | "iret" | "iretd") {
                    next = None;
                    return false;
                }
                if m != "call" && m.starts_with('j') {
                    let op = ins.op_str().trim();
                    let t = op.strip_prefix("0x").map(|h| i64::from_str_radix(h, 16).expect("jump op_str"));
                    let sw = if m == "jmp" && t.is_none() { table_jmp(op) } else { None };
                    if let Some(table) = sw {
                        arms_found.push(-1 - table); // decoded below, after the borrow of the decoder ends
                    }
                    if let Some(t) = t {
                        if a0 <= t && t < ce && t - a0 < REACH && !seen.contains(&t) {
                            arms_found.push(t);
                        }
                    }
                    if m == "jmp" {
                        next = None;
                        return false;
                    }
                }
                if seen.contains(&cur) {
                    stop_outer = true;
                    return false;
                }
                true
            });
            // Python appends to `pending` in instruction order; table arms before the direct target.
            for x in arms_found {
                if x < 0 {
                    let table = -1 - x;
                    for arm in table_entries(|va, k| d.read_bytes(va, k), table, |vv| (code_start as i64) <= vv && vv < ce, 256) {
                        let arm = arm as i64;
                        if a0 <= arm && arm < ce && arm - a0 < REACH && !seen.contains(&arm) {
                            pending.push(arm);
                        }
                    }
                } else {
                    pending.push(x);
                }
            }
            if !advanced {
                break;
            }
            if stop_outer {
                break;
            }
            va = next;
        }
    }
    out
}

/// The interior bytes (address + 1 .. address + size) of a body's instructions, as ranges.
fn body_interior(d: &mut Disassembler, addr: u32, code_start: u32, code_end: u32) -> Vec<(u32, u8)> {
    body_instructions(d, addr, code_start, code_end).into_iter().filter(|&(_, n)| n > 1).map(|(a, n)| (a, n as u8)).collect()
}

fn add_marks(counts: &mut [u32], body: &[(u32, u8)], code_start: u32, code_end: u32, sign: i64) {
    for &(ia, n) in body {
        for k in ia as u64 + 1..ia as u64 + n as u64 {
            if code_start as u64 <= k && k < code_end as u64 {
                let c = &mut counts[(k - code_start as u64) as usize];
                *c = (*c as i64 + sign) as u32;
            }
        }
    }
}

fn inside_counts(counts: &[u32], functions: &BTreeMap<u32, i64>, keep: &FxSet<u32>, code_start: u32, code_end: u32) -> BTreeSet<u32> {
    functions
        .keys()
        .copied()
        .filter(|&a| code_start <= a && a < code_end && counts[(a - code_start) as usize] != 0 && !keep.contains(&a))
        .collect()
}

/// disasm32.drop_mid_instruction_entries. interior_of(skip) is "some body outside skip marks this
/// byte": a count of the bodies marking each byte, less the bodies in skip, is the same test, with
/// every body walked once (a body's walk depends on its address only).
fn drop_mid_instruction_entries(
    d: &mut Disassembler,
    functions: &mut BTreeMap<u32, i64>,
    code_start: u32,
    code_end: u32,
    callers: &FxMap<u32, Vec<u32>>,
    weak: &FxSet<u32>,
) -> usize {
    let mut dropped = 0;
    let mut gone: FxSet<u32> = FxSet::default();
    let n = (code_end - code_start) as usize;
    let mut bodies: FxMap<u32, Vec<(u32, u8)>> = FxMap::default();
    let mut counts = vec![0u32; n];
    let live: Vec<u32> = functions.iter().filter(|(_, &sz)| sz > 0).map(|(&a, _)| a).collect();
    // only the weak entries' bodies are read every round; the few others needed are walked again
    for a in live {
        let b = body_interior(d, a, code_start, code_end);
        add_marks(&mut counts, &b, code_start, code_end, 1);
        if weak.contains(&a) {
            bodies.insert(a, b);
        }
    }
    let mut body_of = |d: &mut Disassembler, bodies: &FxMap<u32, Vec<(u32, u8)>>, a: u32| -> Vec<(u32, u8)> {
        match bodies.get(&a) {
            Some(b) => b.clone(),
            None => body_interior(d, a, code_start, code_end),
        }
    };
    for _ in 0..4 {
        let keep: FxSet<u32> = callers.iter().filter(|(_, cs)| cs.iter().any(|c| functions.contains_key(c))).map(|(&t, _)| t).collect();
        let mut evict: BTreeSet<u32> = BTreeSet::new();
        for &a in weak {
            if !functions.contains_key(&a) || keep.contains(&a) || functions[&a] <= 0 {
                continue;
            }
            let hit = bodies[&a].iter().any(|&(ia, is)| {
                (ia as u64 + 1..ia as u64 + is as u64).any(|k| k <= u32::MAX as u64 && keep.contains(&(k as u32)) && functions.contains_key(&(k as u32)))
            });
            if hit {
                evict.insert(a);
            }
        }
        let mut m1 = counts.clone();
        for &a in &evict {
            let b = body_of(d, &bodies, a);
            add_marks(&mut m1, &b, code_start, code_end, -1);
        }
        let first = inside_counts(&m1, functions, &keep, code_start, code_end);
        let mut m2 = m1;
        for &a in first.iter().filter(|a| !evict.contains(a)) {
            if functions[&a] > 0 {
                let b = body_of(d, &bodies, a);
                add_marks(&mut m2, &b, code_start, code_end, -1);
            }
        }
        let second = inside_counts(&m2, functions, &keep, code_start, code_end);
        let mut bogus: BTreeSet<u32> = evict.clone();
        bogus.extend(first.intersection(&second).copied());
        if bogus.is_empty() {
            break;
        }
        for &a in &bogus {
            if functions[&a] > 0 {
                let b = body_of(d, &bodies, a);
                add_marks(&mut counts, &b, code_start, code_end, -1);
            }
            functions.remove(&a);
            bodies.remove(&a);
        }
        dropped += bogus.len();
        gone.extend(bogus.iter().copied());
        eprintln!("[*] Dropped {} entries that are not instruction boundaries", bogus.len());
    }
    if !gone.is_empty() {
        let starts: Vec<u32> = functions.keys().copied().collect();
        for &addr in &starts {
            let e = addr as i64 + functions[&addr];
            if e >= 0 && e <= u32::MAX as i64 && gone.contains(&(e as u32)) {
                let i = starts.partition_point(|&s| s <= addr);
                let nx = if i < starts.len() { starts[i] as i64 } else { code_end as i64 };
                functions.insert(addr, nx - addr as i64);
            }
        }
    }
    dropped
}

fn clamp_extents(functions: &mut BTreeMap<u32, Func>, code_end: u32) -> usize {
    let starts: Vec<u32> = functions.iter().filter(|(_, f)| f.kind == Kind::Start).map(|(&a, _)| a).collect();
    let mut moved = 0;
    for (&addr, f) in functions.iter_mut() {
        if f.size <= 0 {
            continue;
        }
        let i = starts.partition_point(|&s| s <= addr);
        let limit = if i < starts.len() { starts[i] as i64 } else { code_end as i64 };
        if addr as i64 + f.size <= limit {
            continue;
        }
        let new = (limit - addr as i64).max(0);
        f.size = new;
        f.end = addr as i64 + new;
        moved += 1;
    }
    moved
}

fn close_dispatch_targets(
    d: &mut Disassembler,
    functions: &mut BTreeMap<u32, i64>,
    code_start: u32,
    code_end: u32,
    aliases: &mut BTreeSet<u32>,
    interior: &[u8],
) -> usize {
    let (cs, ce) = (code_start as i64, code_end as i64);
    let inside = |va: i64| interior[(va - cs) as usize] == 1;
    let mut total = 0;
    let mut md = Decoder::new(true);
    for _ in 0..3 {
        let mut wanted: BTreeSet<u32> = BTreeSet::new();
        let entries: Vec<(u32, i64)> = functions.iter().map(|(&a, &s)| (a, s)).collect();
        for (addr, size) in entries {
            if size <= 0 {
                continue;
            }
            let code = match d.read_bytes(addr as i64, size) {
                Some(c) => c,
                None => &[],
            };
            let end = addr as i64 + size;
            let a64 = addr as i64;
            let mut tables: Vec<i64> = Vec::new();
            let mut imms: Vec<i64> = Vec::new();
            md.each(code, addr, |ins| {
                let mn = ins.mnemonic();
                let m = mn.split_whitespace().last().unwrap_or("");
                if !(m == "jmp" || m == "call" || is_cond_mnemonic(m)) {
                    return true;
                }
                if mn == "jmp" {
                    if let Some(t) = table_jmp(ins.op_str()) {
                        tables.push(t);
                    }
                }
                for o in ins.ops() {
                    if o.kind == OP_IMM {
                        imms.push((o.imm as u64 & 0xFFFF_FFFF) as i64);
                    }
                }
                true
            });
            for table in tables {
                for t in table_entries(|va, k| d.read_bytes(va, k), table, |v| cs <= v && v < ce, 256) {
                    let t64 = t as i64;
                    if !(a64 <= t64 && t64 < end || functions.contains_key(&t) || inside(t64)) {
                        wanted.insert(t);
                    }
                }
            }
            for t in imms {
                if a64 <= t && t < end || functions.contains_key(&(t as u32)) {
                    continue;
                }
                if cs <= t && t < ce && !inside(t) {
                    wanted.insert(t as u32);
                }
            }
        }
        if wanted.is_empty() {
            break;
        }
        let starts: Vec<u32> = functions.keys().copied().collect();
        for &t in &wanted {
            let i = starts.partition_point(|&s| s <= t);
            let nx = if i < starts.len() { starts[i] as i64 } else { ce };
            functions.insert(t, nx - t as i64);
            aliases.insert(t);
        }
        total += wanted.len();
        eprintln!("[*] Added {} branch targets that had no dispatchable body", wanted.len());
    }
    total
}

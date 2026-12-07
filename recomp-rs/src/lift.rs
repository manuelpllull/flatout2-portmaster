//! Port of pcrecomp tools/lift/lift32.py (Lifter: x86-32 -> C, global-register model), as run by
//! scripts/run_lift.py (precise_carry=True, no patch sites, no relocation, no function names).
//! The C text is byte-identical to the Python's; the reasons behind each emitted form are in
//! lift32.py's comments.

use crate::cs::{Decoder, Op, OP_IMM, OP_MEM, OP_REG};
use crate::fx::FxSet;
use crate::simd;
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub const R_EAX: u32 = 19;
pub const R_ECX: u32 = 22;
pub const R_EDX: u32 = 24;
pub const R_EBX: u32 = 21;
pub const R_ESP: u32 = 30;
pub const R_EBP: u32 = 20;
pub const R_ESI: u32 = 29;
pub const R_EDI: u32 = 23;
pub const R_FS: u32 = 32;
pub const R_GS: u32 = 33;
pub const R_CS: u32 = 11;
pub const R_DS: u32 = 17;
pub const R_ES: u32 = 28;
pub const R_SS: u32 = 49;
pub const R_ST0: u32 = 114;

pub fn reg32(r: u32) -> Option<&'static str> {
    Some(match r {
        19 => "eax",
        22 => "ecx",
        24 => "edx",
        21 => "ebx",
        30 => "esp",
        20 => "ebp",
        29 => "esi",
        23 => "edi",
        _ => return None,
    })
}
pub fn reg16(r: u32) -> Option<&'static str> {
    Some(match r {
        3 => "eax",
        12 => "ecx",
        18 => "edx",
        8 => "ebx",
        47 => "esp",
        6 => "ebp",
        45 => "esi",
        14 => "edi",
        _ => return None,
    })
}
pub fn reg8l(r: u32) -> Option<&'static str> {
    Some(match r {
        2 => "eax",
        10 => "ecx",
        16 => "edx",
        5 => "ebx",
        _ => return None,
    })
}
pub fn reg8h(r: u32) -> Option<&'static str> {
    Some(match r {
        1 => "eax",
        9 => "ecx",
        13 => "edx",
        4 => "ebx",
        _ => return None,
    })
}

fn is_seg(r: u32) -> bool {
    matches!(r, R_CS | R_DS | R_ES | R_FS | R_GS | R_SS)
}

pub fn reg_name(r: u32) -> String {
    if let Some(n) = reg32(r).or_else(|| reg16(r)).or_else(|| reg8l(r)).or_else(|| reg8h(r)) {
        return n.to_string();
    }
    if (R_ST0..=R_ST0 + 7).contains(&r) {
        return format!("_st[{}]", r - R_ST0);
    }
    match r {
        R_CS => "_seg_cs".into(),
        R_DS => "_seg_ds".into(),
        R_ES => "_seg_es".into(),
        R_FS => "_seg_fs".into(),
        R_GS => "_seg_gs".into(),
        R_SS => "_seg_ss".into(),
        _ => format!("0 /* unknown reg {r} */"),
    }
}

pub fn op_bits(op: &Op) -> u32 {
    (if op.size == 0 { 4 } else { op.size as u32 }) * 8
}

/// One instruction as run_lift.rebuild makes it: full operands, "rep ret" spelled "ret".
pub struct Ins {
    pub address: u32,
    pub size: u32,
    pub mnemonic: String,
    pub op_str: String,
    pub bytes: Vec<u8>,
    pub ops: Vec<Op>,
}

impl Ins {
    pub fn branch_target(&self) -> Option<u32> {
        match self.ops.first() {
            Some(o) if o.kind == OP_IMM => Some((o.imm as u64 & 0xFFFF_FFFF) as u32),
            _ => None,
        }
    }
}

pub struct LBlock {
    pub start: u32,
    pub instructions: Vec<Ins>,
}

pub struct LFunc {
    pub address: u32,
    /// sorted by start (the catalog's order), starts unique
    pub blocks: Vec<LBlock>,
    pub jump_targets: Vec<u32>,
}

fn stack_bits(insn: &Ins, op: &Op) -> u32 {
    if op.kind == OP_REG && is_seg(op.reg) {
        let n = insn.bytes.len().saturating_sub(1);
        return if insn.bytes[..n].contains(&0x66) { 16 } else { 32 };
    }
    op_bits(op)
}

fn cond_entry(jform: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match jform {
        "je" | "jz" => ("CMP_EQ", Some("TEST_Z")),
        "jne" | "jnz" => ("CMP_NE", Some("TEST_NZ")),
        "ja" => ("CMP_A", None),
        "jae" => ("CMP_AE", None),
        "jb" => ("CMP_B", None),
        "jbe" => ("CMP_BE", None),
        "jg" => ("CMP_G", None),
        "jge" => ("CMP_GE", None),
        "jl" => ("CMP_L", Some("TEST_S")),
        "jle" => ("CMP_LE", None),
        "js" => ("CMP_S", Some("TEST_S")),
        "jns" => ("CMP_NS", Some("TEST_NS")),
        "jo" => ("CMP_O", None),
        "jno" => ("CMP_NO", None),
        "jp" => ("CMP_P", None),
        "jnp" => ("CMP_NP", None),
        _ => return None,
    })
}

pub fn is_cond_map(m: &str) -> bool {
    cond_entry(m).is_some()
}

fn cond_code(j: &str) -> Option<&'static str> {
    Some(match j {
        "je" | "jz" => "CC_E",
        "jne" | "jnz" => "CC_NE",
        "js" => "CC_S",
        "jns" => "CC_NS",
        "jg" | "jnle" => "CC_G",
        "jge" | "jnl" => "CC_GE",
        "jl" | "jnge" => "CC_L",
        "jle" | "jng" => "CC_LE",
        "ja" | "jnbe" => "CC_A",
        "jae" | "jnb" | "jnc" => "CC_AE",
        "jb" | "jnae" | "jc" => "CC_B",
        "jbe" | "jna" => "CC_BE",
        "jo" => "CC_O",
        "jno" => "CC_NO",
        "jp" | "jpe" => "CC_P",
        "jnp" | "jpo" => "CC_NP",
        _ => return None,
    })
}

fn flag_kind(setter: &str) -> &'static str {
    match setter {
        "cmp" | "sub" => "FK_CMP",
        "dec" => "FK_DEC",
        "add" => "FK_ADD",
        "inc" => "FK_INC",
        "and" | "or" | "xor" | "test" => "FK_TEST",
        "bt" | "bts" | "btr" | "btc" => "FK_BT",
        "fcom" => "FK_FCOM",
        "eflags" => "FK_EFLAGS",
        _ => "FK_CMP",
    }
}

fn fcmov_jcc(m: &str) -> Option<&'static str> {
    Some(match m {
        "fcmovb" => "jb",
        "fcmovnb" => "jae",
        "fcmove" => "je",
        "fcmovne" => "jne",
        "fcmovbe" => "jbe",
        "fcmovnbe" => "ja",
        "fcmovu" => "jp",
        "fcmovnu" => "jnp",
        _ => return None,
    })
}

const SW: &str = "(((_fpu_cmp >= 0x10000) ? (uint32_t)(_fpu_cmp & 0x4700) : _fpu_cmp == 2 ? 0x4500u : _fpu_cmp < 0 ? 0x0100u : _fpu_cmp == 0 ? 0x4000u : 0x0000u) | ((((uint32_t)-_fp_top) & 7u) << 11))";

pub struct Lifter<'a> {
    pub iat: &'a BTreeMap<u32, (String, String)>,
    pub lifted: &'a FxSet<u32>,
    pub hook_sites: FxSet<u32>,
    pub flag_state: Option<(&'static str, &'static str)>,
    pub flag_seq: u64,
    flag_width: Option<u32>,
    insn_flag_width: u32,
    labels: Option<FxSet<u32>>,
    jump_targets: Option<FxSet<u32>>,
    names: Decoder,
}

fn hex_disp(d: i64) -> String {
    if d > 0 {
        format!("0x{:X}", d)
    } else {
        format!("(-0x{:X})", -(d as i128))
    }
}

impl<'a> Lifter<'a> {
    pub fn new(iat: &'a BTreeMap<u32, (String, String)>, lifted: &'a FxSet<u32>, hook_sites: FxSet<u32>) -> Self {
        Lifter {
            iat,
            lifted,
            hook_sites,
            flag_state: None,
            flag_seq: 0,
            flag_width: None,
            insn_flag_width: 32,
            labels: None,
            jump_targets: None,
            names: Decoder::new(false),
        }
    }

    pub fn cs_reg_name(&self, r: u32) -> String {
        self.names.reg_name(r)
    }

    pub fn fmt_imm(op: &Op) -> String {
        let val = op.imm as u64 & 0xFFFF_FFFF;
        if val > 0xFFFF {
            format!("0x{:08X}u", val)
        } else if val > 9 {
            format!("0x{:X}u", val)
        } else {
            val.to_string()
        }
    }

    pub fn fmt_read(&self, op: &Op) -> String {
        match op.kind {
            OP_REG => {
                let r = op.reg;
                if let Some(n) = reg32(r) {
                    return n.into();
                }
                if let Some(n) = reg16(r) {
                    return format!("LO16({n})");
                }
                if let Some(n) = reg8l(r) {
                    return format!("LO8({n})");
                }
                if let Some(n) = reg8h(r) {
                    return format!("HI8({n})");
                }
                reg_name(r)
            }
            OP_IMM => Self::fmt_imm(op),
            OP_MEM => self.fmt_mem_read(op, op.size as u32),
            _ => "???".into(),
        }
    }

    pub fn fmt_write(&self, op: &Op, value: &str) -> String {
        match op.kind {
            OP_REG => {
                let r = op.reg;
                if let Some(n) = reg32(r) {
                    return format!("{n} = {value}");
                }
                if let Some(n) = reg16(r) {
                    return format!("SET_LO16({n}, {value})");
                }
                if let Some(n) = reg8l(r) {
                    return format!("SET_LO8({n}, {value})");
                }
                if let Some(n) = reg8h(r) {
                    return format!("SET_HI8({n}, {value})");
                }
                if (R_ST0..=R_ST0 + 7).contains(&r) {
                    return format!("_st[{}] = {value}", r - R_ST0);
                }
                if matches!(r, 11 | 17 | 28 | 29 | 30 | 49) {
                    return format!("(void)({value}) /* seg reg write */");
                }
                format!("(void)({value}) /* unknown reg {r} */")
            }
            OP_MEM => self.fmt_mem_write(op, op.size as u32, value),
            _ => format!("??? = {value}"),
        }
    }

    pub fn fmt_mem_addr(&self, op: &Op) -> String {
        let mut parts: Vec<String> = Vec::new();
        if op.base != 0 {
            parts.push(reg_name(op.base));
        }
        if op.index != 0 {
            let idx = reg_name(op.index);
            if op.scale > 1 {
                parts.push(format!("{idx} * {}", op.scale));
            } else {
                parts.push(idx);
            }
        }
        if op.disp != 0 {
            parts.push(hex_disp(op.disp));
        }
        if parts.is_empty() {
            parts.push("0".into());
        }
        let addr = parts.join(" + ");
        if op.segment == R_FS {
            return format!("FS_BASE + ({addr})");
        }
        if op.segment == R_GS {
            return format!("GS_BASE + ({addr})");
        }
        addr
    }

    pub fn fmt_mem_read(&self, op: &Op, size: u32) -> String {
        let a = self.fmt_mem_addr(op);
        match size {
            1 => format!("MEM8({a})"),
            2 => format!("MEM16({a})"),
            8 => format!("MEM64({a})"),
            _ => format!("MEM32({a})"),
        }
    }

    pub fn fmt_mem_write(&self, op: &Op, size: u32, value: &str) -> String {
        let a = self.fmt_mem_addr(op);
        match size {
            1 => format!("MEM8({a}) = (uint8_t)({value})"),
            2 => format!("MEM16({a}) = (uint16_t)({value})"),
            8 => format!("MEM64({a}) = {value}"),
            _ => format!("MEM32({a}) = {value}"),
        }
    }

    fn string_cmp_base<'m>(insn: &Ins, m: &'m str) -> Option<&'m str> {
        let base = m.split_whitespace().last().unwrap_or("");
        if !matches!(base, "cmpsb" | "cmpsw" | "cmpsd" | "scasb" | "scasw" | "scasd") {
            return None;
        }
        for &b in &insn.bytes {
            if matches!(b, 0xF0 | 0xF2 | 0xF3 | 0x66 | 0x67 | 0x2E | 0x36 | 0x3E | 0x26 | 0x64 | 0x65) {
                continue;
            }
            return if matches!(b, 0xA6 | 0xA7 | 0xAE | 0xAF) { Some(base) } else { None };
        }
        None
    }

    fn shift_count(&self, op: &Op) -> (String, Option<i64>) {
        if op.kind == OP_IMM {
            let n = op.imm & 31;
            return (format!("{n}u"), Some(n));
        }
        (format!("(({}) & 31)", self.fmt_read(op)), None)
    }

    fn shift_out_cf(a: &str, count: &str, n: Option<i64>, width: i64, kind: &str) -> String {
        let top = width - 1;
        if n == Some(0) {
            return "_cf".into();
        }
        if let Some(n) = n {
            if kind == "left" {
                return if n <= width { format!("((({a}) >> {}) & 1u)", width - n) } else { "0u".into() };
            }
            if kind == "right" {
                return if n <= width { format!("((({a}) >> {}) & 1u)", n - 1) } else { "0u".into() };
            }
            return format!("((({a}) >> {}) & 1u)", if n <= width { n - 1 } else { top });
        }
        if kind == "left" {
            return format!("(({count}) <= {width} ? ((({a}) >> ({width} - ({count}))) & 1u) : 0u)");
        }
        if kind == "right" {
            return format!("(({count}) <= {width} ? ((({a}) >> (({count}) - 1)) & 1u) : 0u)");
        }
        format!("(({count}) <= {width} ? ((({a}) >> (({count}) - 1)) & 1u) : ((({a}) >> {top}) & 1u))")
    }

    fn shift_flags(res: &str, count: &str, width: i64) -> String {
        let aligned = if width >= 32 { res.to_string() } else { format!("((uint32_t)({res}) << {})", 32 - width) };
        format!("if ({count}) {{ _flag_a = recomp_flags_pack({aligned}, _cf, 0, 0); _flag_b = 0; _flag_k = FK_EFLAGS; }}")
    }

    fn flag_capture(&mut self, a: &str, b: &str, width: u32) -> String {
        self.flag_seq += 1;
        self.flag_width = Some(width);
        self.insn_flag_width = width;
        if width >= 32 {
            return format!("_flag_a = (uint32_t)({a}); _flag_b = (uint32_t)({b});");
        }
        let sh = 32 - width;
        format!("_flag_a = (uint32_t)({a}) << {sh}; _flag_b = (uint32_t)({b}) << {sh};")
    }

    pub fn make_condition(&self, mnem: &str) -> String {
        let key = if let Some(r) = mnem.strip_prefix("cmov") {
            format!("j{r}")
        } else if let Some(r) = mnem.strip_prefix("set") {
            format!("j{r}")
        } else {
            mnem.to_string()
        };
        let (cmp_macro, test_macro) = match cond_entry(&key) {
            Some(e) => e,
            None => return format!("/* unknown condition: {mnem} */ _cf"),
        };
        let jform = key.as_str();
        let (setter, ops) = match self.flag_state {
            None => {
                return match cond_code(jform) {
                    Some(cc) => format!("recomp_cond_cf(_flag_k, _flag_a, _flag_b, {cc}, _cf)"),
                    None => format!("/* no flag state for {mnem} */ _cf"),
                };
            }
            Some(s) => s,
        };
        if (setter == "inc" || setter == "dec") && matches!(jform, "jb" | "jae" | "ja" | "jbe") {
            let zf = if setter == "dec" { format!("CMP_EQ({ops})") } else { format!("recomp_cond(_flag_k, {ops}, CC_E)") };
            return match jform {
                "jb" => "(_cf != 0)".into(),
                "jae" => "(_cf == 0)".into(),
                "ja" => format!("(_cf == 0 && !{zf})"),
                _ => format!("(_cf != 0 || {zf})"),
            };
        }
        if jform == "jp" || jform == "jnp" {
            let parts: Vec<&str> = ops.split(',').map(|x| x.trim()).collect();
            if parts.len() >= 2 {
                let (fa, fb) = (parts[0], parts[1]);
                let res = match setter {
                    "cmp" | "sub" | "dec" => Some(format!("({fa} - {fb})")),
                    "add" | "inc" => Some(format!("({fa} + {fb})")),
                    "test" | "and" | "or" | "xor" => Some(format!("({fa} & {fb})")),
                    _ => None,
                };
                if let Some(res) = res {
                    let w = self.flag_width.unwrap_or(32);
                    let pf = format!("RECOMP_PF({res}, {})", if w < 32 { 32 - w } else { 0 });
                    return if jform == "jp" { pf } else { format!("(!{pf})") };
                }
            }
        }
        if setter == "eflags" {
            if jform == "jp" || jform == "jnp" {
                let pf = "((_flag_a >> 2) & 1u)";
                return if jform == "jp" { pf.into() } else { format!("(!{pf})") };
            }
            return match cond_code(jform) {
                Some(cc) => format!("recomp_cond(FK_EFLAGS, _flag_a, 0, {cc})"),
                None => format!("/* eflags: unmapped {mnem} */ 0"),
            };
        }
        match setter {
            "cmp" => format!("{cmp_macro}({ops})"),
            "test" | "and" => {
                let t = match jform {
                    "jbe" => Some(format!("TEST_Z({ops})")),
                    "ja" => Some(format!("TEST_NZ({ops})")),
                    "jb" => Some("0".to_string()),
                    "jae" => Some("1".to_string()),
                    "jg" => Some(format!("TEST_G({ops})")),
                    "jle" => Some(format!("TEST_LE({ops})")),
                    "jge" => Some(format!("TEST_NS({ops})")),
                    "jl" => Some(format!("TEST_S({ops})")),
                    _ => None,
                };
                if let Some(t) = t {
                    return t;
                }
                match test_macro {
                    Some(tm) => format!("{tm}({ops})"),
                    None => format!("{cmp_macro}({ops})"),
                }
            }
            "sub" => format!("/* sub result */ {cmp_macro}({ops})"),
            "or" | "xor" => match test_macro {
                Some(tm) => format!("/* {setter} result */ {tm}({ops})"),
                None => format!("/* {setter} result */ {cmp_macro}({ops})"),
            },
            "dec" => format!("/* dec result */ {cmp_macro}({ops})"),
            "add" | "inc" => {
                let jcc = if let Some(r) = mnem.strip_prefix("cmov") {
                    format!("j{r}")
                } else if let Some(r) = mnem.strip_prefix("set") {
                    format!("j{r}")
                } else {
                    mnem.to_string()
                };
                match cond_code(&jcc) {
                    Some(cc) => format!("/* {setter} result */ recomp_cond(_flag_k, {ops}, {cc})"),
                    None => format!("/* {setter}: unmapped {mnem} */ 0"),
                }
            }
            "fcom" => {
                let j = mnem.replace("set", "j").replace("cmov", "j");
                let op = match j.as_str() {
                    "jb" | "jl" => Some("<"),
                    "jbe" | "jle" => Some("<="),
                    "ja" | "jg" => Some(">"),
                    "jae" | "jge" => Some(">="),
                    "je" | "jz" => Some("=="),
                    "jne" | "jnz" => Some("!="),
                    _ => None,
                };
                match op {
                    Some(op) => format!("({ops} {op} 0)"),
                    None => format!("/* fcom: unmapped {mnem} */ ({ops} != 0)"),
                }
            }
            "bt" => {
                if cmp_macro == "CMP_B" {
                    format!("BT_CF({ops})")
                } else if cmp_macro == "CMP_AE" {
                    format!("(!BT_CF({ops}))")
                } else {
                    format!("/* bt */ {cmp_macro}({ops})")
                }
            }
            _ => format!("/* flag from {setter} */ {cmp_macro}({ops})"),
        }
    }

    pub fn lift_instruction(&mut self, insn: &Ins) -> Vec<String> {
        let seq0 = self.flag_seq;
        self.insn_flag_width = 32;
        let mut lines = self.lift_one(insn);
        if self.flag_seq != seq0 {
            if let Some((setter, _)) = self.flag_state {
                let mut fk = flag_kind(setter).to_string();
                if self.insn_flag_width < 32 {
                    fk = format!("FK_NARROW({fk}, {})", 32 - self.insn_flag_width);
                }
                lines.push(format!("_flag_k = {fk};"));
            }
        }
        lines
    }

    fn fmt_fpu_src(&self, ops: &[Op]) -> String {
        if ops.is_empty() {
            return "_st[1]".into();
        }
        let op = if ops.len() == 1 { &ops[0] } else { &ops[1] };
        if op.kind == OP_MEM {
            let addr = self.fmt_mem_addr(op);
            return match op.size {
                4 => format!("(double)*(float*)ADDR({addr})"),
                8 => format!("*(double*)ADDR({addr})"),
                _ => format!("(double)MEM32({addr})"),
            };
        }
        if op.kind == OP_REG {
            return format!("_st[{}]", op.reg as i64 - R_ST0 as i64);
        }
        "_st[1]".into()
    }

    fn fpu_popdst(ops: &[Op]) -> String {
        let mut i: i64 = 1;
        if let Some(o) = ops.first() {
            if o.kind == OP_REG && (R_ST0..=R_ST0 + 7).contains(&o.reg) {
                i = (o.reg - R_ST0) as i64;
            }
        }
        format!("_st[{}]", if i != 0 { i - 1 } else { 0 })
    }

    fn fpu_dst(ops: &[Op]) -> String {
        if ops.len() >= 2 && ops[0].kind == OP_REG {
            return format!("_st[{}]", ops[0].reg as i64 - R_ST0 as i64);
        }
        "_st[0]".into()
    }

    fn computed_jump(&self, expr: &str, comment: &str) -> Vec<String> {
        let mut arms: Vec<u32> = match (&self.jump_targets, &self.labels) {
            (Some(j), Some(l)) => j.iter().copied().filter(|a| l.contains(a)).collect(),
            _ => vec![],
        };
        arms.sort_unstable();
        if arms.is_empty() {
            return vec![format!("RECOMP_ITAIL({expr}); return; {comment}")];
        }
        let mut lines = vec![format!("{{ uint32_t _jt = {expr}; {comment}"), "switch (_jt) {".to_string()];
        for l in arms {
            lines.push(format!("case 0x{l:08X}u: goto L_{l:08X};"));
        }
        lines.push("default: RECOMP_ITAIL(_jt); return;".into());
        lines.push("} }".into());
        lines
    }

    fn lift_one(&mut self, insn: &Ins) -> Vec<String> {
        let mut m: &str = &insn.mnemonic;
        if m.starts_with("lock") {
            let rest = m[4..].trim();
            m = if !rest.is_empty() { rest } else { insn.op_str.split_whitespace().next().unwrap_or("") };
        }
        let ops = &insn.ops[..];
        let mut lines: Vec<String> = Vec::new();

        if simd::handles(self, insn) {
            let mut out = simd::emit(self, insn);
            out.push(format!("/* 0x{:08X}: {} {} */", insn.address, insn.mnemonic, insn.op_str));
            return out;
        }
        let comment = format!("/* 0x{:08X}: {} {} */", insn.address, insn.mnemonic, insn.op_str);
        let c = &comment;
        let last = m.split_whitespace().last().unwrap_or("");

        match m {
            "mov" => {
                if ops.len() == 2 {
                    let v = self.fmt_read(&ops[1]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &v)));
                }
            }
            "movzx" => {
                if ops.len() == 2 {
                    let v = self.fmt_read(&ops[1]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("(uint32_t){v}"))));
                }
            }
            "movsx" => {
                if ops.len() == 2 {
                    let v = self.fmt_read(&ops[1]);
                    let cast = if ops[1].size == 1 { "(int32_t)(int8_t)" } else { "(int32_t)(int16_t)" };
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{cast}{v}"))));
                }
            }
            "lea" => {
                if ops.len() == 2 && ops[1].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[1]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &a)));
                }
            }
            "xchg" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    lines.push(format!("{{ uint32_t _tmp = {a}; {c}"));
                    lines.push(format!("  {};", self.fmt_write(&ops[0], &b)));
                    lines.push(format!("  {}; }}", self.fmt_write(&ops[1], "_tmp")));
                }
            }
            "bswap" => {
                if ops.len() == 1 {
                    let r = self.fmt_read(&ops[0]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("BSWAP32({r})"))));
                }
            }
            "push" => {
                if ops.len() == 1 {
                    let v = self.fmt_read(&ops[0]);
                    let macro_ = if stack_bits(insn, &ops[0]) == 16 { "PUSH16" } else { "PUSH32" };
                    lines.push(format!("{macro_}(esp, {v}); {c}"));
                }
            }
            "pop" => {
                if ops.len() == 1 {
                    if stack_bits(insn, &ops[0]) == 16 {
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], "POP16_VAL(esp)")));
                    } else if ops[0].kind == OP_REG {
                        lines.push(format!("{} = POP32_VAL(esp); {c}", reg_name(ops[0].reg)));
                    } else {
                        lines.push(format!("POP32(esp, {}); {c}", self.fmt_read(&ops[0])));
                    }
                }
            }
            "pushad" | "pushal" => lines.push(format!("PUSHAD(); {c}")),
            "popad" | "popal" => lines.push(format!("POPAD(); {c}")),
            "pushfd" => lines.push(format!("PUSH32(esp, recomp_eflags(_flag_k, _flag_a, _flag_b, _cf, _df)); {c}")),
            "popfd" => {
                lines.push(format!("{{ uint32_t _fl = POP32_VAL(esp); {c}"));
                lines.push("  _flag_k = FK_EFLAGS; _flag_a = _fl; _flag_b = 0;".into());
                lines.push("  _cf = _fl & 1u; _df = (_fl & 0x400u) ? -1 : 1; }".into());
                self.flag_state = None;
            }
            "add" | "sub" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    let cap = self.flag_capture(&a, &b, op_bits(&ops[0]));
                    lines.push(cap);
                    if m == "add" {
                        lines.push("_cf = (uint32_t)((uint32_t)(_flag_a + _flag_b) < (uint32_t)_flag_a);".into());
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} + {b}"))));
                        self.flag_state = Some(("add", "_flag_a, _flag_b"));
                    } else {
                        lines.push("_cf = (uint32_t)CMP_B(_flag_a, _flag_b);".into());
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} - {b}"))));
                        self.flag_state = Some(("sub", "_flag_a, _flag_b"));
                    }
                }
            }
            "inc" | "dec" => {
                if ops.len() == 1 {
                    let a = self.fmt_read(&ops[0]);
                    let cap = self.flag_capture(&a, "1", op_bits(&ops[0]));
                    lines.push(cap);
                    let (sym, st) = if m == "inc" { ("+", "inc") } else { ("-", "dec") };
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} {sym} 1"))));
                    self.flag_state = Some((st, "_flag_a, _flag_b"));
                }
            }
            "neg" => {
                if ops.len() == 1 {
                    let a = self.fmt_read(&ops[0]);
                    let cap = self.flag_capture("0", &a, op_bits(&ops[0]));
                    lines.push(cap);
                    lines.push(format!("_cf = ({a}) != 0;"));
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("(uint32_t)(-(int32_t){a})"))));
                    self.flag_state = Some(("sub", "_flag_a, _flag_b"));
                }
            }
            "not" => {
                if ops.len() == 1 {
                    let a = self.fmt_read(&ops[0]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("~{a}"))));
                }
            }
            "mul" | "imul" if ops.len() == 1 => {
                let a = self.fmt_read(&ops[0]);
                let w = ops[0].size;
                if w == 1 && m == "mul" {
                    lines.push(format!("{{ uint32_t _r = (uint32_t)LO8(eax) * (uint8_t)({a}); {c}"));
                    lines.push("  SET_LO16(eax, _r); uint32_t _ov = (_r >> 8) != 0;".into());
                } else if w == 1 {
                    lines.push(format!("{{ int32_t _r = (int32_t)(int8_t)LO8(eax) * (int8_t)({a}); {c}"));
                    lines.push("  SET_LO16(eax, (uint16_t)_r); uint32_t _ov = _r != (int8_t)_r;".into());
                } else if w == 2 && m == "mul" {
                    lines.push(format!("{{ uint32_t _r = (uint32_t)LO16(eax) * (uint16_t)({a}); {c}"));
                    lines.push("  SET_LO16(eax, _r); SET_LO16(edx, _r >> 16); uint32_t _ov = (_r >> 16) != 0;".into());
                } else if w == 2 {
                    lines.push(format!("{{ int32_t _r = (int32_t)(int16_t)LO16(eax) * (int16_t)({a}); {c}"));
                    lines.push("  SET_LO16(eax, (uint16_t)_r); SET_LO16(edx, (uint16_t)(_r >> 16)); uint32_t _ov = _r != (int16_t)_r;".into());
                } else if m == "mul" {
                    lines.push(format!("{{ uint64_t _r = (uint64_t)eax * (uint32_t)({a}); {c}"));
                    lines.push("  eax = (uint32_t)_r; edx = (uint32_t)(_r >> 32); uint32_t _ov = edx != 0;".into());
                } else {
                    lines.push(format!("{{ int64_t _r = (int64_t)(int32_t)eax * (int32_t)({a}); {c}"));
                    lines.push("  eax = (uint32_t)_r; edx = (uint32_t)(_r >> 32); uint32_t _ov = _r != (int32_t)_r;".into());
                }
                lines.push("  _flag_k = FK_EFLAGS; _flag_a = _ov ? 0x801u : 0u; _flag_b = 0; _cf = _ov; }".into());
                self.flag_state = None;
            }
            "imul" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("(uint32_t)((int32_t){a} * (int32_t){b})"))));
                } else if ops.len() == 3 {
                    let b = self.fmt_read(&ops[1]);
                    let cc = self.fmt_read(&ops[2]);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("(uint32_t)((int32_t){b} * (int32_t){cc})"))));
                }
            }
            "div" | "idiv" => {
                if ops.len() == 1 {
                    let d = self.fmt_read(&ops[0]);
                    let w = ops[0].size;
                    if w == 1 && m == "div" {
                        lines.push(format!("{{ uint32_t _n = LO16(eax), _d = (uint8_t)({d}); {c}"));
                        lines.push("  SET_LO16(eax, _d ? ((_n % _d) << 8) | ((_n / _d) & 0xFFu) : 0u); }".into());
                    } else if w == 1 {
                        lines.push(format!("{{ int32_t _n = (int16_t)LO16(eax), _d = (int8_t)({d}); {c}"));
                        lines.push("  SET_LO16(eax, _d ? (((uint32_t)(_n % _d) & 0xFFu) << 8) | ((uint32_t)(_n / _d) & 0xFFu) : 0u); }".into());
                    } else if w == 2 && m == "div" {
                        lines.push(format!("{{ uint32_t _n = (LO16(edx) << 16) | LO16(eax), _d = (uint16_t)({d}); {c}"));
                        lines.push("  SET_LO16(eax, _d ? _n / _d : 0u); SET_LO16(edx, _d ? _n % _d : 0u); }".into());
                    } else if w == 2 {
                        lines.push(format!("{{ int32_t _n = (int32_t)((LO16(edx) << 16) | LO16(eax)), _d = (int16_t)({d}); {c}"));
                        lines.push("  int _ok = _d && !(_d == -1 && _n == INT32_MIN);".into());
                        lines.push("  SET_LO16(eax, _ok ? (uint32_t)(_n / _d) : 0u); SET_LO16(edx, _ok ? (uint32_t)(_n % _d) : 0u); }".into());
                    } else if m == "div" {
                        lines.push(format!("{{ uint64_t _dividend = ((uint64_t)edx << 32) | eax; uint32_t _dv = (uint32_t){d}; {c}"));
                        lines.push("  if (_dv) { eax = (uint32_t)(_dividend / _dv); edx = (uint32_t)(_dividend % _dv); }".into());
                        lines.push("  else { eax = 0; edx = 0; } }".into());
                    } else {
                        lines.push(format!("{{ int64_t _dividend = ((int64_t)(int32_t)edx << 32) | eax; int32_t _dv = (int32_t){d}; {c}"));
                        lines.push("  if (_dv && !(_dv == -1 && _dividend == INT64_MIN)) { eax = (uint32_t)((int32_t)(_dividend / _dv)); edx = (uint32_t)((int32_t)(_dividend % _dv)); }".into());
                        lines.push("  else { eax = 0; edx = 0; } }".into());
                    }
                }
            }
            "and" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    let cap = self.flag_capture(&a, &b, op_bits(&ops[0]));
                    lines.push(cap);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} & {b}"))));
                    lines.push("_cf = 0;".into());
                    self.flag_state = Some(("and", "_flag_a, _flag_b"));
                }
            }
            "or" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    let x = format!("({a} | {b})");
                    let cap = self.flag_capture(&x, &x, op_bits(&ops[0]));
                    lines.push(cap);
                    lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} | {b}"))));
                    lines.push("_cf = 0;".into());
                    self.flag_state = Some(("or", "_flag_a, _flag_b"));
                }
            }
            "xor" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    if ops[0].kind == OP_REG && ops[1].kind == OP_REG && ops[0].reg == ops[1].reg {
                        let cap = self.flag_capture("0", "0", op_bits(&ops[0]));
                        lines.push(cap);
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], "0")));
                    } else {
                        let x = format!("({a} ^ {b})");
                        let cap = self.flag_capture(&x, &x, op_bits(&ops[0]));
                        lines.push(cap);
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("{a} ^ {b}"))));
                    }
                    lines.push("_cf = 0;".into());
                    self.flag_state = Some(("xor", "_flag_a, _flag_b"));
                }
            }
            "shl" | "sal" | "shr" | "sar" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let (b, bn) = self.shift_count(&ops[1]);
                    let w = op_bits(&ops[0]) as i64;
                    let (res, kind, wv) = match m {
                        "shr" => (format!("({a} >> {b})"), "right", format!("{a} >> {b}")),
                        "sar" => (format!("((uint32_t)((int32_t){a} >> {b}))"), "arith", format!("(uint32_t)((int32_t){a} >> {b})")),
                        _ => (format!("({a} << {b})"), "left", format!("{a} << {b}")),
                    };
                    lines.push(format!("if ({b}) _cf = {}; {c}", Self::shift_out_cf(&a, &b, bn, w, kind)));
                    lines.push(Self::shift_flags(&res, &b, w));
                    if m == "sar" {
                        lines.push(format!("{};", self.fmt_write(&ops[0], &wv)));
                    } else {
                        lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &wv)));
                    }
                    self.flag_state = None;
                }
            }
            "shrd" | "shld" => {
                if ops.len() == 3 {
                    let d = self.fmt_read(&ops[0]);
                    let s = self.fmt_read(&ops[1]);
                    let (cnt, cn) = self.shift_count(&ops[2]);
                    let w = op_bits(&ops[0]) as i64;
                    let live = match cn {
                        None => format!("({cnt}) && ({cnt}) < {w}"),
                        Some(n) => (if 0 < n && n < w { "1" } else { "0" }).to_string(),
                    };
                    if live == "0" {
                        lines.push(format!("/* {m} by {cnt}: undefined, dst held */ {c}"));
                        self.flag_state = None;
                        return lines;
                    }
                    let (expr, kind) = if m == "shrd" {
                        (format!("(({live}) ? ((({d}) >> ({cnt})) | ((uint32_t)({s}) << ({w} - ({cnt})))) : ({d}))"), "right")
                    } else {
                        (format!("(({live}) ? ((({d}) << ({cnt})) | ((uint32_t)({s}) >> ({w} - ({cnt})))) : ({d}))"), "left")
                    };
                    lines.push(format!("if ({live}) _cf = {}; {c}", Self::shift_out_cf(&d, &cnt, cn, w, kind)));
                    lines.push(Self::shift_flags(&expr, &live, w));
                    lines.push(format!("{};", self.fmt_write(&ops[0], &expr)));
                    self.flag_state = None;
                }
            }
            "rol" | "ror" | "rcl" | "rcr" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    let w = op_bits(&ops[0]) as u64;
                    let wr = self.fmt_write(&ops[0], "_rv");
                    let mask = if w == 32 { "0xFFFFFFFFu".to_string() } else { format!("{}u", (1u64 << w) - 1) };
                    let modulo = if m == "rcl" || m == "rcr" { w + 1 } else { w };
                    let step = match m {
                        "rcr" => format!("uint32_t _rb = _rv & 1u; _rv = ((_rv >> 1) | (_cf << {})) & {mask}; _cf = _rb;", w - 1),
                        "rcl" => format!("uint32_t _rb = (_rv >> {}) & 1u; _rv = ((_rv << 1) | _cf) & {mask}; _cf = _rb;", w - 1),
                        "ror" => format!("uint32_t _rb = _rv & 1u; _rv = ((_rv >> 1) | (_rb << {})) & {mask}; _cf = _rb;", w - 1),
                        _ => format!("uint32_t _rb = (_rv >> {}) & 1u; _rv = ((_rv << 1) | _rb) & {mask}; _cf = _rb;", w - 1),
                    };
                    lines.push(format!(
                        "{{ uint32_t _rv = ({a}) & {mask}, _rn = (({b}) & 31) % {modulo}u; for (uint32_t _i=0;_i<_rn;_i++){{ {step} }} if (_rn) {{ _flag_a = recomp_eflags_setcf(_flag_k, _flag_a, _flag_b, _cf, _df); _flag_b = 0; _flag_k = FK_EFLAGS; }} {wr}; }} {c}"
                    ));
                    self.flag_state = None;
                }
            }
            "cmp" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    lines.push(format!("/* cmp {a}, {b} */ {c}"));
                    let cap = self.flag_capture(&a, &b, op_bits(&ops[0]));
                    lines.push(cap);
                    lines.push("_cf = (uint32_t)CMP_B(_flag_a, _flag_b);".into());
                    self.flag_state = Some(("cmp", "_flag_a, _flag_b"));
                }
                self.flag_seq += 1;
            }
            "test" => {
                if ops.len() == 2 {
                    let a = self.fmt_read(&ops[0]);
                    let b = self.fmt_read(&ops[1]);
                    lines.push(format!("/* test {a}, {b} */ {c}"));
                    let cap = self.flag_capture(&a, &b, op_bits(&ops[0]));
                    lines.push(cap);
                    lines.push("_cf = 0;".into());
                    self.flag_state = Some(("test", "_flag_a, _flag_b"));
                }
            }
            "bt" | "bts" | "btr" | "btc" => {
                if ops.len() == 2 {
                    let (a, idx, wbase): (String, String, Option<String>);
                    if ops[0].kind == OP_MEM && ops[1].kind == OP_REG {
                        let off = self.fmt_read(&ops[1]);
                        let base = self.fmt_mem_addr(&ops[0]);
                        let addr = format!("(({base}) + (uint32_t)(((int32_t)({off}) >> 5) * 4))");
                        a = format!("MEM32({addr})");
                        idx = format!("(({off}) & 31)");
                        wbase = Some(addr);
                    } else {
                        a = self.fmt_read(&ops[0]);
                        idx = format!("(({}) & 31)", self.fmt_read(&ops[1]));
                        wbase = None;
                    }
                    lines.push(format!("/* {m} {a}, {idx} */ {c}"));
                    let cap = self.flag_capture(&a, &idx, 32);
                    lines.push(cap);
                    self.flag_state = Some(("bt", "_flag_a, _flag_b"));
                    if m != "bt" {
                        let op = match m {
                            "bts" => "|",
                            "btr" => "& ~",
                            _ => "^",
                        };
                        let v = format!("_flag_a {op} (1u << _flag_b)");
                        let w = match &wbase {
                            Some(addr) => format!("MEM32({addr}) = {v}"),
                            None => self.fmt_write(&ops[0], &v),
                        };
                        lines.push(format!("{w}; {c}"));
                    }
                }
            }
            _ => return self.lift_rest(insn, m, last, lines, comment),
        }
        lines
    }

    fn lift_rest(&mut self, insn: &Ins, m: &str, last: &str, mut lines: Vec<String>, comment: String) -> Vec<String> {
        let ops = &insn.ops[..];
        let c = &comment;
        let is_setcc = m.starts_with("set") && is_cond_map(&format!("j{}", &m[3..]));
        let is_cmovcc = m.starts_with("cmov") && is_cond_map(&format!("j{}", &m[4..]));
        if is_setcc {
            if ops.len() == 1 {
                let cond = self.make_condition(m);
                lines.push(format!("{}; {c}", self.fmt_write(&ops[0], &format!("({cond}) ? 1 : 0"))));
            }
            return lines;
        }
        if is_cmovcc {
            if ops.len() == 2 {
                let cond = self.make_condition(m);
                let src = self.fmt_read(&ops[1]);
                lines.push(format!("if ({cond}) {{ {}; }} {c}", self.fmt_write(&ops[0], &src)));
            }
            return lines;
        }
        if m == "adc" {
            if ops.len() == 2 {
                let a = self.fmt_read(&ops[0]);
                let b = self.fmt_read(&ops[1]);
                lines.push(format!("{{ uint32_t _aa = {a}, _ab = {b}, _ac = recomp_carry(_flag_k, _flag_a, _flag_b, _cf); {c}"));
                lines.push(format!("  {};", self.fmt_write(&ops[0], "_aa + _ab + _ac")));
                lines.push("  _flag_a = recomp_flags_adc(_aa, _ab, _ac); _flag_b = 0;".into());
                lines.push("  _flag_k = FK_EFLAGS; _cf = _flag_a & 1u; }".into());
                self.flag_state = None;
            }
            return lines;
        }
        if m == "sbb" {
            if ops.len() == 2 {
                let a = self.fmt_read(&ops[0]);
                let b = self.fmt_read(&ops[1]);
                let value = if ops[0].kind == OP_REG && ops[1].kind == OP_REG && ops[0].reg == ops[1].reg {
                    "_sc ? 0xFFFFFFFFu : 0"
                } else {
                    "_sa - _sb - _sc"
                };
                lines.push(format!("{{ uint32_t _sa = {a}, _sb = {b}, _sc = recomp_carry(_flag_k, _flag_a, _flag_b, _cf); {c}"));
                lines.push(format!("  {};", self.fmt_write(&ops[0], value)));
                lines.push("  _flag_a = recomp_flags_sbb(_sa, _sb, _sc); _flag_b = 0;".into());
                lines.push("  _flag_k = FK_EFLAGS; _cf = _flag_a & 1u; }".into());
                self.flag_state = None;
            }
            return lines;
        }
        // movs/stos/lods (the opcode guard keeps SSE movsd out)
        if matches!(last, "movsb" | "movsd" | "movsw" | "stosb" | "stosw" | "stosd" | "lodsb" | "lodsw" | "lodsd") && !insn.bytes.is_empty() && {
            let op = insn
                .bytes
                .iter()
                .copied()
                .find(|b| !matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x66 | 0x67 | 0xF0 | 0xF2 | 0xF3))
                .unwrap_or(0);
            matches!(op, 0xA4 | 0xA5 | 0xAA | 0xAB | 0xAC | 0xAD)
        } {
            let base = last;
            let rep = m.contains(' ') || insn.bytes.iter().take(4).any(|&b| b == 0xF2 || b == 0xF3);
            let esz: u32 = match base.as_bytes()[4] {
                b'b' => 1,
                b'w' => 2,
                _ => 4,
            };
            if base.starts_with("movs") {
                if rep {
                    lines.push(format!(
                        "{{ uint32_t _n = ecx, _b = _n * {esz}u; {c} if (_df > 0) {{ memmove((void*)ADDR(edi), (void*)ADDR(esi), _b); esi += _b; edi += _b; }} else {{ memmove((void*)ADDR(edi - _b + {esz}u), (void*)ADDR(esi - _b + {esz}u), _b); esi -= _b; edi -= _b; }} ecx = 0; }}"
                    ));
                } else if esz == 1 {
                    lines.push(format!("MEM8(edi) = MEM8(esi); esi += _df; edi += _df; {c}"));
                } else if esz == 2 {
                    lines.push(format!("MEM16(edi) = MEM16(esi); esi += _df * 2; edi += _df * 2; {c}"));
                } else {
                    lines.push(format!("MEM32(edi) = MEM32(esi); esi += _df * 4; edi += _df * 4; {c}"));
                }
            } else if base.starts_with("stos") {
                if rep {
                    let fill = |p: &str| match esz {
                        1 => format!("memset((void*)ADDR({p}), LO8(eax), _n)"),
                        2 => format!("MEMSET16((void*)ADDR({p}), (uint16_t)LO16(eax), _n)"),
                        _ => format!("MEMSET32((void*)ADDR({p}), eax, _n)"),
                    };
                    lines.push(format!(
                        "{{ uint32_t _n = ecx, _b = _n * {esz}u; {c} if (_df > 0) {{ {}; edi += _b; }} else {{ {}; edi -= _b; }} ecx = 0; }}",
                        fill("edi"),
                        fill(&format!("edi - _b + {esz}u"))
                    ));
                } else if esz == 1 {
                    lines.push(format!("MEM8(edi) = LO8(eax); edi += _df; {c}"));
                } else if esz == 2 {
                    lines.push(format!("MEM16(edi) = (uint16_t)LO16(eax); edi += _df * 2; {c}"));
                } else {
                    lines.push(format!("MEM32(edi) = eax; edi += _df * 4; {c}"));
                }
            } else if esz == 1 {
                lines.push(format!("SET_LO8(eax, MEM8(esi)); esi += _df; {c}"));
            } else if esz == 2 {
                lines.push(format!("SET_LO16(eax, MEM16(esi)); esi += _df * 2; {c}"));
            } else {
                lines.push(format!("eax = MEM32(esi); esi += _df * 4; {c}"));
            }
            return lines;
        }
        if let Some(base) = Self::string_cmp_base(insn, m) {
            let parts: Vec<&str> = m.split_whitespace().collect();
            let rep = if parts.len() > 1 { parts[0] } else { "" };
            let size: u32 = match base.as_bytes()[base.len() - 1] {
                b'b' => 1,
                b'w' => 2,
                _ => 4,
            };
            let mem = match size {
                1 => "MEM8",
                2 => "MEM16",
                _ => "MEM32",
            };
            let step = if size == 1 { "_df".to_string() } else { format!("(_df * {size})") };
            let load = if base.starts_with("cmps") {
                format!("_a = {mem}(esi); _b = {mem}(edi); esi += {step}; edi += {step};")
            } else {
                let acc = match size {
                    1 => "LO8(eax)",
                    2 => "LO16(eax)",
                    _ => "eax",
                };
                format!("_a = {acc}; _b = {mem}(edi); edi += {step};")
            };
            let stop = match rep {
                "rep" | "repe" | "repz" => Some("_a != _b"),
                "repne" | "repnz" => Some("_a == _b"),
                _ => None,
            };
            match stop {
                None => {
                    lines.push(format!("{{ uint32_t _a, _b; {load} _flag_a = _a; _flag_b = _b; _cf = (uint32_t)CMP_B(_a, _b); }} {c}"));
                    self.flag_state = Some(("cmp", "_flag_a, _flag_b"));
                }
                Some(stop) => {
                    lines.push(format!(
                        "if (ecx) {{ uint32_t _a = 0, _b = 0; while (ecx) {{ {load} ecx--; if ({stop}) break; }} _flag_a = _a; _flag_b = _b; _cf = (uint32_t)CMP_B(_a, _b); _flag_k = FK_CMP; }} {c}"
                    ));
                    self.flag_state = None;
                }
            }
            self.flag_seq += 1;
            return lines;
        }
        match m {
            "call" => {
                match insn.branch_target().filter(|&t| t != 0) {
                    Some(t) => {
                        if let Some((dll, f)) = self.iat.get(&t) {
                            lines.push(format!("/* call [{dll}]{f} */"));
                            lines.push(format!("RECOMP_ICALL(0x{t:08X}u); {c}"));
                        } else if !self.lifted.contains(&t) {
                            lines.push(format!("RECOMP_ICALL(0x{t:08X}u); {c} /* not lifted */"));
                        } else {
                            lines.push(format!("RECOMP_CALL(sub_{t:08X}); {c}"));
                        }
                    }
                    None => {
                        if !ops.is_empty() && ops[0].kind == OP_MEM {
                            lines.push(format!("RECOMP_ICALL(MEM32({})); {c}", self.fmt_mem_addr(&ops[0])));
                        } else if !ops.is_empty() && ops[0].kind == OP_REG {
                            lines.push(format!("RECOMP_ICALL({}); {c}", self.fmt_read(&ops[0])));
                        } else {
                            lines.push(format!("RECOMP_ICALL(0); /* unresolved */ {c}"));
                        }
                    }
                }
                lines.push("RECOMP_FLAGS_IN();".into());
                self.flag_state = None;
            }
            "ret" | "retn" => {
                if !ops.is_empty() && ops[0].kind == OP_IMM {
                    lines.push(format!("RECOMP_FLAGS_OUT(); esp += {}; return; {c}", 4 + ops[0].imm));
                } else {
                    lines.push(format!("RECOMP_FLAGS_OUT(); esp += 4; return; {c}"));
                }
            }
            "retf" => lines.push(format!("return; /* far return */ {c}")),
            "jmp" => {
                let t = insn.branch_target().filter(|&t| t != 0);
                match t {
                    Some(t) if self.labels.as_ref().map_or(false, |l| !l.contains(&t)) => {
                        lines.push(format!("RECOMP_ITAIL(0x{t:08X}u); return; {c}"));
                    }
                    Some(t) => lines.push(format!("goto L_{t:08X}; {c}")),
                    None => {
                        if !ops.is_empty() && ops[0].kind == OP_MEM {
                            let e = format!("MEM32({})", self.fmt_mem_addr(&ops[0]));
                            lines.extend(self.computed_jump(&e, c));
                        } else if !ops.is_empty() && ops[0].kind == OP_REG {
                            let e = self.fmt_read(&ops[0]);
                            lines.extend(self.computed_jump(&e, c));
                        } else {
                            lines.push(format!("RECOMP_ITAIL(0); return; /* unresolved */ {c}"));
                        }
                    }
                }
            }
            _ if is_cond_map(m) => {
                let t = insn.branch_target().filter(|&t| t != 0);
                let cond = self.make_condition(m);
                match t {
                    Some(t) if self.labels.as_ref().map_or(false, |l| !l.contains(&t)) => {
                        lines.push(format!("if ({cond}) {{ RECOMP_ITAIL(0x{t:08X}u); return; }} {c}"));
                    }
                    Some(t) => lines.push(format!("if ({cond}) goto L_{t:08X}; {c}")),
                    None => lines.push(format!("if ({cond}) {{ /* indirect jcc */ }} {c}")),
                }
            }
            _ => return self.lift_fpu_misc(insn, m, lines, comment),
        }
        lines
    }

    fn lift_fpu_misc(&mut self, insn: &Ins, m: &str, mut lines: Vec<String>, comment: String) -> Vec<String> {
        let ops = &insn.ops[..];
        let c = &comment;
        let st = |o: &Op| o.reg as i64 - R_ST0 as i64;
        match m {
            "fld" => {
                if !ops.is_empty() {
                    if ops[0].kind == OP_MEM {
                        if ops[0].size == 4 {
                            lines.push(format!("fp_push(*(float*)&{}); {c}", self.fmt_mem_read(&ops[0], 4)));
                        } else if ops[0].size == 8 {
                            lines.push(format!("fp_push(*(double*)ADDR({})); {c}", self.fmt_mem_addr(&ops[0])));
                        } else {
                            lines.push(format!("fp_push(fp_ld80((const uint8_t*)ADDR({}))); {c}", self.fmt_mem_addr(&ops[0])));
                        }
                    } else {
                        lines.push(format!("fp_push(_st[{}]); {c}", st(&ops[0])));
                    }
                }
            }
            "fild" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[0]);
                    match ops[0].size {
                        2 => lines.push(format!("fp_push((double)(int16_t)MEM16({a})); {c}")),
                        4 => lines.push(format!("fp_push((double)(int32_t)MEM32({a})); {c}")),
                        _ => lines.push(format!("fp_push_i64((int64_t)MEM64({a})); {c}")),
                    }
                }
            }
            "fstp" => {
                if !ops.is_empty() {
                    if ops[0].kind == OP_MEM {
                        let a = self.fmt_mem_addr(&ops[0]);
                        match ops[0].size {
                            4 => lines.push(format!("{{ float _v = (float)fp_pop(); *(float*)ADDR({a}) = _v; }} {c}")),
                            8 => lines.push(format!("{{ double _v = fp_pop(); *(double*)ADDR({a}) = _v; }} {c}")),
                            _ => lines.push(format!("fp_st80((uint8_t*)ADDR({a}), fp_pop()); {c}")),
                        }
                    } else {
                        let i = st(&ops[0]);
                        lines.push(format!("{{ _st[{i}] = _st[0]; g_st_i64[{i}] = g_st_i64[0]; fp_pop(); }} {c}"));
                    }
                }
            }
            "fst" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[0]);
                    if ops[0].size == 4 {
                        lines.push(format!("{{ float _v = (float)_st[0]; *(float*)ADDR({a}) = _v; }} {c}"));
                    } else if ops[0].size == 8 {
                        lines.push(format!("*(double*)ADDR({a}) = _st[0]; {c}"));
                    }
                }
            }
            "fistp" | "fist" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[0]);
                    let src = if m == "fistp" { "fp_pop()" } else { "_st[0]" };
                    match ops[0].size {
                        2 => lines.push(format!("MEM16({a}) = (int16_t)fp_to_int({src}); {c}")),
                        4 => lines.push(format!("MEM32({a}) = (uint32_t)(int32_t)fp_to_int({src}); {c}")),
                        _ => {
                            let pop = if m == "fistp" { " (void)fp_pop();" } else { "" };
                            lines.push(format!("{{ int64_t _q = fp_st0_to_i64(_st[0], g_st_i64[0], _fpu_cw);{pop} MEM64({a}) = (uint64_t)_q; }} {c}"));
                        }
                    }
                }
            }
            "fadd" | "fsub" | "fmul" | "fdiv" => {
                let op = match m {
                    "fadd" => "+",
                    "fsub" => "-",
                    "fmul" => "*",
                    _ => "/",
                };
                if !ops.is_empty() {
                    lines.push(format!("{} {op}= {}; {c}", Self::fpu_dst(ops), self.fmt_fpu_src(ops)));
                } else {
                    lines.push(format!("_st[0] {op}= _st[1]; {c}"));
                }
            }
            "faddp" => lines.push(format!("{{ double _v = fp_pop(); {} += _v; }} {c}", Self::fpu_popdst(ops))),
            "fsubp" => lines.push(format!("{{ double _v = fp_pop(); {} -= _v; }} {c}", Self::fpu_popdst(ops))),
            "fsubr" => {
                if !ops.is_empty() {
                    let d = Self::fpu_dst(ops);
                    lines.push(format!("{d} = {} - {d}; {c}", self.fmt_fpu_src(ops)));
                }
            }
            "fsubrp" => {
                let d = Self::fpu_popdst(ops);
                lines.push(format!("{{ double _v = fp_pop(); {d} = _v - {d}; }} {c}"));
            }
            "fmulp" => lines.push(format!("{{ double _v = fp_pop(); {} *= _v; }} {c}", Self::fpu_popdst(ops))),
            "fdivp" => {
                let d = Self::fpu_popdst(ops);
                lines.push(format!("{{ double _v = fp_pop(); {d} = _v == 0.0 ? {d} : {d} / _v; }} {c}"));
            }
            "fdivr" => {
                if !ops.is_empty() {
                    let d = Self::fpu_dst(ops);
                    lines.push(format!("{d} = {} / {d}; {c}", self.fmt_fpu_src(ops)));
                }
            }
            "fdivrp" => {
                let d = Self::fpu_popdst(ops);
                lines.push(format!("{{ double _v = fp_pop(); {d} = {d} == 0.0 ? _v : _v / {d}; }} {c}"));
            }
            "fchs" => lines.push(format!("_st[0] = -_st[0]; {c}")),
            "fabs" => lines.push(format!("_st[0] = fabs(_st[0]); {c}")),
            "fimul" | "fiadd" | "fisub" | "fisubr" | "fidiv" | "fidivr" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[0]);
                    let src = if ops[0].size == 2 { format!("(double)(int16_t)MEM16({a})") } else { format!("(double)(int32_t)MEM32({a})") };
                    let op = match m {
                        "fimul" => Some("*"),
                        "fiadd" => Some("+"),
                        "fisub" => Some("-"),
                        "fidiv" => Some("/"),
                        _ => None,
                    };
                    if let Some(op) = op {
                        lines.push(format!("_st[0] = _st[0] {op} {src}; {c}"));
                    } else if m == "fisubr" {
                        lines.push(format!("_st[0] = {src} - _st[0]; {c}"));
                    } else {
                        lines.push(format!("_st[0] = {src} / _st[0]; {c}"));
                    }
                }
            }
            "fsqrt" => lines.push(format!("_st[0] = sqrt(_st[0]); {c}")),
            "fxch" => {
                if !ops.is_empty() {
                    lines.push(format!("fp_xch({}); {c}", st(&ops[ops.len() - 1])));
                } else {
                    lines.push(format!("fp_xch(1); {c}"));
                }
            }
            "fincstp" => lines.push(format!("(void)fp_pop(); {c}")),
            "fdecstp" => lines.push(format!("fp_push(0.0); {c}")),
            "ffree" | "ffreep" => lines.push(format!("/* {m} (no-op in fixed-window FPU stack) */ {c}")),
            "fcompp" | "fucompp" => {
                lines.push(format!("_fpu_cmp = FPU_CMP(_st[0], _st[1]); {c}"));
                lines.push("fp_pop(); fp_pop();".into());
                lines.push("_flag_a = (uint32_t)_fpu_cmp; _flag_b = 0;".into());
                self.flag_state = Some(("fcom", "_fpu_cmp"));
                self.flag_seq += 1;
            }
            "fcomi" | "fucomi" | "fcompi" | "fucompi" | "fcomip" | "fucomip" => {
                lines.push(format!("_flag_a = SSE_COMI(_st[0], {}); _flag_b = 0; _cf = _flag_a & 1u; {c}", self.fmt_fpu_src(ops)));
                if matches!(m, "fcompi" | "fucompi" | "fcomip" | "fucomip") {
                    lines.push("fp_pop();".into());
                }
                self.flag_state = Some(("eflags", "_flag_a, _flag_b"));
                self.flag_seq += 1;
            }
            _ if fcmov_jcc(m).is_some() => {
                let i = if !ops.is_empty() { st(&ops[ops.len() - 1]) } else { 1 };
                lines.push(format!("if ({}) _st[0] = _st[{i}]; {c}", self.make_condition(fcmov_jcc(m).unwrap())));
            }
            "fcom" | "fcomp" | "fucom" | "fucomp" => {
                if !ops.is_empty() {
                    lines.push(format!("_fpu_cmp = FPU_CMP(_st[0], {}); {c}", self.fmt_fpu_src(ops)));
                } else {
                    lines.push(format!("_fpu_cmp = FPU_CMP(_st[0], _st[1]); {c}"));
                }
                if m == "fcomp" || m == "fucomp" {
                    lines.push("fp_pop();".into());
                }
                lines.push("_flag_a = (uint32_t)_fpu_cmp; _flag_b = 0;".into());
                self.flag_state = Some(("fcom", "_fpu_cmp"));
                self.flag_seq += 1;
            }
            "fnstsw" | "fstsw" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    lines.push(format!("MEM16({}) = (uint16_t){SW}; {c}", self.fmt_mem_addr(&ops[0])));
                } else {
                    lines.push(format!("eax = (eax & 0xFFFF0000u) | {SW}; {c}"));
                }
            }
            "lahf" => lines.push(format!("SET_HI8(eax, (recomp_eflags(_flag_k, _flag_a, _flag_b, _cf, _df) & 0xD5u) | 2u); {c}")),
            "fnstenv" | "fstenv" => {
                let a = self.fmt_mem_addr(&ops[0]);
                lines.push(format!(
                    "{{ uint32_t _e = {a}; MEM32(_e) = 0xFFFF0000u | _fpu_cw; MEM32(_e + 4) = 0xFFFF0000u | {SW}; MEM32(_e + 8) = 0xFFFFFFFFu; MEM32(_e + 12) = 0; MEM32(_e + 16) = 0; MEM32(_e + 20) = 0; MEM32(_e + 24) = 0xFFFF0000u; }} {c}"
                ));
                lines.push("_fpu_cw |= 0x3Fu;".into());
            }
            "fldenv" => lines.push(format!("_fpu_cw = MEM16({}); {c}", self.fmt_mem_addr(&ops[0]))),
            "sahf" => {
                lines.push(format!("_flag_a = (eax >> 8) & 0xD5u; _flag_b = 0; _cf = _flag_a & 1u; _flag_k = FK_EFLAGS; {c}"));
                self.flag_state = Some(("eflags", "_flag_a, _flag_b"));
                self.flag_seq += 1;
            }
            "fxam" => lines.push(format!(
                "{{ double _v = _st[0]; uint32_t _c = isnan(_v) ? 0x0100u : isinf(_v) ? 0x0500u : _v == 0.0 ? 0x4000u : (fabs(_v) < 2.2250738585072014e-308) ? 0x4400u : 0x0400u; if (signbit(_v)) _c |= 0x0200u; _fpu_cmp = (int)(0x10000u | _c); }} {c}"
            )),
            "xlatb" | "xlat" => lines.push(format!("SET_LO8(eax, MEM8(ebx + LO8(eax))); {c}")),
            "ftst" => {
                lines.push(format!("_fpu_cmp = FPU_CMP(_st[0], 0.0); {c}"));
                self.flag_state = Some(("fcom", "_fpu_cmp"));
                self.flag_seq += 1;
            }
            "fldl2e" => lines.push(format!("fp_push(1.4426950408889634); /* log2(e) */ {c}")),
            "fldl2t" => lines.push(format!("fp_push(3.321928094887362); /* log2(10) */ {c}")),
            "fldln2" => lines.push(format!("fp_push(0.6931471805599453); /* ln(2) */ {c}")),
            "fldlg2" => lines.push(format!("fp_push(0.30102999566398120); /* log10(2) */ {c}")),
            "fyl2x" => lines.push(format!("{{ double _x = fp_pop(); _st[0] *= log(_x) / 0.6931471805599453; }} {c}")),
            "fyl2xp1" => lines.push(format!("{{ double _x = fp_pop(); _st[0] *= log(_x + 1.0) / 0.6931471805599453; }} {c}")),
            "f2xm1" => lines.push(format!("_st[0] = pow(2.0, _st[0]) - 1.0; {c}")),
            "fptan" => lines.push(format!("_st[0] = tan(_st[0]); fp_push(1.0); _fpu_cmp = 1; {c}")),
            "fpatan" => lines.push(format!("{{ double _x = fp_pop(); _st[0] = atan2(_st[0], _x); }} {c}")),
            "fprem" | "fprem1" => lines.push(format!("_st[0] = fmod(_st[0], _st[1]); _fpu_cmp = 1; {c}")),
            "fscale" => lines.push(format!("_st[0] *= pow(2.0, (double)(int)_st[1]); {c}")),
            "fnclex" | "fclex" => lines.push(format!("/* fclex: no exception state modelled */ {c}")),
            "fnsave" | "fsave" | "frstor" => lines.push(format!("/* {m}: FPU state is not a memory image here */ {c}")),
            "fld1" => lines.push(format!("fp_push(1.0); {c}")),
            "fldz" => lines.push(format!("fp_push(0.0); {c}")),
            "fldpi" => lines.push(format!("fp_push(3.14159265358979323846); {c}")),
            "fsin" => lines.push(format!("_st[0] = sin(_st[0]); _fpu_cmp = 1; {c}")),
            "fcos" => lines.push(format!("_st[0] = cos(_st[0]); _fpu_cmp = 1; {c}")),
            "fsincos" => lines.push(format!("{{ double _a = _st[0]; _st[0] = cos(_a); fp_push(sin(_a)); }} _fpu_cmp = 1; {c}")),
            "frndint" => lines.push(format!("_st[0] = fp_round_cw(_st[0], _fpu_cw); /* frndint */ {c}")),
            "movss" => {
                if ops.len() == 2 {
                    lines.push(format!("/* {m} */ {c}"));
                    lines.push("/* SSE movss not yet implemented */".into());
                }
            }
            _ if m == "nop" || m.starts_with("nop") => lines.push(format!("/* nop */ {c}")),
            "int3" => lines.push(format!("/* int3 breakpoint */ return; {c}")),
            "cdq" => lines.push(format!("edx = ((int32_t)eax < 0) ? 0xFFFFFFFFu : 0; {c}")),
            "cwde" => lines.push(format!("eax = (uint32_t)(int32_t)(int16_t)LO16(eax); {c}")),
            "cwd" => lines.push(format!("edx = ((int16_t)LO16(eax) < 0) ? 0xFFFFu : 0; {c}")),
            "cbw" => lines.push(format!("SET_LO16(eax, (uint16_t)(int16_t)(int8_t)LO8(eax)); {c}")),
            "cld" => lines.push(format!("_df = 1; {c}")),
            "std" => lines.push(format!("_df = -1; {c}")),
            "clc" | "stc" | "cmc" => {
                let set_cf = match m {
                    "cmc" => "_cf = !(recomp_eflags(_flag_k, _flag_a, _flag_b, _cf, _df) & 1u);",
                    "clc" => "_cf = 0;",
                    _ => "_cf = 1;",
                };
                lines.push(format!("{{ {set_cf} _flag_a = recomp_eflags_setcf(_flag_k, _flag_a, _flag_b, _cf, _df); _flag_b = 0; _flag_k = FK_EFLAGS; }} {c}"));
                self.flag_state = None;
            }
            "leave" => lines.push(format!("esp = ebp; ebp = POP32_VAL(esp); {c}")),
            "enter" => {
                if ops.len() >= 2 {
                    lines.push(format!("PUSH32(esp, ebp); ebp = esp; esp -= {}; {c}", self.fmt_read(&ops[0])));
                }
            }
            "cpuid" => lines.push(format!("CPUID(eax, ebx, ecx, edx); {c}")),
            "rdtsc" => lines.push(format!("{{ uint64_t _t = __rdtsc(); eax = (uint32_t)_t; edx = (uint32_t)(_t >> 32); }} {c}")),
            "jecxz" | "jcxz" => {
                let reg = if m == "jecxz" { "ecx" } else { "LO16(ecx)" };
                if let Some(o) = ops.first().filter(|o| o.kind == OP_IMM) {
                    lines.push(format!("if ({reg} == 0) goto L_{:08X}; {c}", o.imm));
                }
            }
            "loop" | "loope" | "loopne" => {
                let extra = if m == "loop" { "" } else { " && _cf == 0" };
                if let Some(o) = ops.first().filter(|o| o.kind == OP_IMM) {
                    lines.push(format!("if (--ecx != 0{extra}) goto L_{:08X}; {c}", o.imm));
                }
            }
            "scasd" => {
                lines.push(format!("_flag_a = eax; _flag_b = MEM32(edi); _flag_k = FK_CMP; edi += _df * 4; {c}"));
                self.flag_state = Some(("cmp", "_flag_a, _flag_b"));
                self.flag_seq += 1;
            }
            "les" | "lds" | "lfs" | "lgs" | "lss" => {
                if ops.len() >= 2 && ops[1].kind == OP_MEM {
                    let a = self.fmt_mem_addr(&ops[1]);
                    lines.push(format!("{}; _seg_{} = MEM16({a} + 4); {c}", self.fmt_write(&ops[0], &format!("MEM32({a})")), &m[1..]));
                }
            }
            "out" | "outsb" | "outsd" | "in" => lines.push(format!("/* {m}: no port I/O under Win32 */ {c}")),
            "wait" | "fwait" => lines.push(format!("/* fwait */ {c}")),
            "fnstcw" | "fstcw" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    lines.push(format!("MEM16({}) = _fpu_cw; {c}", self.fmt_mem_addr(&ops[0])));
                }
            }
            "fldcw" => {
                if !ops.is_empty() && ops[0].kind == OP_MEM {
                    lines.push(format!("_fpu_cw = MEM16({}); {c}", self.fmt_mem_addr(&ops[0])));
                }
            }
            "fninit" | "finit" => lines.push(format!("/* finit */ {c}")),
            _ => {
                // lift32's MMX branches (MMX_BINOPS, MMX_SHIFTS, movq, movd, emms) are unreachable:
                // simd32 takes every one of those mnemonics first.
                let text = format!("{} {}", insn.mnemonic, insn.op_str).replace('"', "'");
                lines.push(format!("RECOMP_UNIMPL(0x{:08X}u, \"{text}\"); {c}", insn.address));
            }
        }
        lines
    }

    fn lift_basic_block(&mut self, block: &LBlock, out: &mut Vec<String>) {
        out.push(format!("L_{:08X}:", block.start));
        let mut emitted = 0;
        for insn in &block.instructions {
            let has_labels = self.labels.as_ref().map_or(false, |l| !l.is_empty());
            if (insn.mnemonic.starts_with('j') || insn.mnemonic.starts_with("loop")) && has_labels {
                if let Some(t) = insn.branch_target() {
                    if t <= insn.address && self.labels.as_ref().unwrap().contains(&t) {
                        out.push("    RECOMP_BACKEDGE();".into());
                    }
                }
            }
            if self.hook_sites.contains(&insn.address) {
                out.push(format!("    RECOMP_HOOK(0x{:08X}u);", insn.address));
            }
            for line in self.lift_instruction(insn) {
                if !line.trim_start().starts_with("/*") {
                    emitted += 1;
                }
                out.push(format!("    {line}"));
            }
        }
        if emitted == 0 {
            out.push("    ;".into());
        }
    }

    pub fn lift_function(&mut self, func: &LFunc) -> String {
        self.lift_function_entries(func, &[])
    }

    /// One C body for a group of catalogue functions that share code (`fo2recomp lift --merge-shared`):
    /// `func` holds the union of their blocks and starts at the group's lead; `extra` are the other
    /// members' entry addresses. Each of those gets a wrapper (after the body) that names its entry
    /// and calls the body, which goes to that entry's label first. The code is then lifted once.
    pub fn lift_group(&mut self, func: &LFunc, extra: &[u32]) -> String {
        let mut s = self.lift_function_entries(func, extra);
        for &x in extra {
            let _ = write!(s, "\n\nvoid sub_{x:08X}(void) {{ RECOMP_GROUP_ENTRY(0x{x:08X}u, sub_{:08X}); }}", func.address);
        }
        s
    }

    fn lift_function_entries(&mut self, func: &LFunc, extra: &[u32]) -> String {
        let mut lines: Vec<String> = Vec::with_capacity(64);
        lines.push(format!("void sub_{:08X}(void) {{", func.address));
        lines.push("    int _fpu_cmp = 0;".into());
        lines.push("    uint32_t _cf = 0;  /* carry flag */".into());
        lines.push("    int _df = 1;  /* direction flag (1=forward, -1=backward) */".into());
        lines.push("    uint32_t _flag_a = 0, _flag_b = 0;  /* flag-operand snapshots */".into());
        lines.push("    uint32_t _flag_k = FK_NONE;  /* which instruction wrote them */".into());
        lines.push("    /* _st[8]/_fp_top/_fpu_cw are GLOBAL (shared x87 stack) */".into());
        lines.push("    RECOMP_REGS_LOCALS".into());
        lines.push(format!("    RECOMP_ENTER(0x{:08X}u);", func.address));
        lines.push(String::new());

        let labels: FxSet<u32> = func.blocks.iter().map(|b| b.start).collect();
        self.jump_targets = Some(func.jump_targets.iter().copied().collect());
        let first = func.blocks.first().map(|b| b.start);
        let has_entry = labels.contains(&func.address);
        self.labels = Some(labels);
        if !extra.is_empty() {
            lines.push("    const uint32_t _ge = RECOMP_GROUP_SEL();".into());
            for &x in extra {
                lines.push(format!("    if (_ge == 0x{x:08X}u) goto L_{x:08X};"));
            }
            lines.push(format!("    goto L_{:08X};", func.address));
            lines.push(String::new());
        } else if let Some(f) = first {
            if f != func.address && has_entry {
                lines.push(format!("    goto L_{:08X};", func.address));
                lines.push(String::new());
            }
        }
        let mut targeted: FxSet<u64> = FxSet::default();
        for b in &func.blocks {
            for insn in &b.instructions {
                if insn.mnemonic.starts_with('j') || insn.mnemonic.starts_with("loop") {
                    let op = insn.op_str.trim();
                    if let Some(h) = op.strip_prefix("0x") {
                        if let Ok(v) = u64::from_str_radix(h, 16) {
                            targeted.insert(v);
                        }
                    }
                }
            }
        }
        let mut prev_end: Option<u64> = None;
        let mut prev_was_jcc = false;
        for b in &func.blocks {
            let addr = b.start as u64;
            let carry = prev_was_jcc && prev_end == Some(addr) && !targeted.contains(&addr);
            if !carry {
                self.flag_state = None;
            }
            let last = b.instructions.last();
            prev_was_jcc = last.map_or(false, |l| l.mnemonic.starts_with('j') && l.mnemonic != "jmp");
            prev_end = last.map(|l| l.address as u64 + l.size as u64);
            self.lift_basic_block(b, &mut lines);
            lines.push(String::new());
        }
        lines.push("}".into());
        let text = lines.join("\n");
        replace_return(&text)
    }
}

/// re.sub(r'\breturn;', 'RECOMP_RETURN();', text)
fn replace_return(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 256);
    let mut i = 0;
    let mut last = 0;
    while let Some(p) = s[i..].find("return;") {
        let at = i + p;
        let word_before = at > 0 && {
            let c = b[at - 1];
            c.is_ascii_alphanumeric() || c == b'_'
        };
        if !word_before {
            out.push_str(&s[last..at]);
            out.push_str("RECOMP_RETURN();");
            last = at + 7;
        }
        i = at + 7;
    }
    out.push_str(&s[last..]);
    out
}

#[allow(dead_code)]
pub fn write_hex(out: &mut String, v: u32) {
    let _ = write!(out, "0x{v:08X}");
}

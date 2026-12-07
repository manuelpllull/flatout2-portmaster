//! Port of pcrecomp tools/lift/simd32.py (MMX/SSE/SSE2 -> C for lift32).

use crate::cs::{Op, OP_IMM, OP_MEM, OP_REG};
use crate::lift::{Ins, Lifter};

const CMP_PRED: [(&str, &str); 8] = [
    ("eq", "(_a == _b)"),
    ("lt", "(_a < _b)"),
    ("le", "(_a <= _b)"),
    ("unord", "(_a != _a || _b != _b)"),
    ("neq", "!(_a == _b)"),
    ("nlt", "!(_a < _b)"),
    ("nle", "!(_a <= _b)"),
    ("ord", "!(_a != _a || _b != _b)"),
];

/// `^cmp(eq|lt|le|unord|neq|nlt|nle|ord)(ss|sd|ps|pd)$` -> (predicate C, width)
fn cmp_re(m: &str) -> Option<(&'static str, &str)> {
    let r = m.strip_prefix("cmp")?;
    if r.len() < 2 {
        return None;
    }
    let (p, w) = r.split_at(r.len() - 2);
    if !matches!(w, "ss" | "sd" | "ps" | "pd") {
        return None;
    }
    CMP_PRED.iter().find(|(k, _)| *k == p).map(|(_, v)| (*v, w))
}

/// packed integer: (kind, lane bits, sign)
fn pint(m: &str) -> Option<(&'static str, u32, &'static str)> {
    for (w, b) in [("b", 8), ("w", 16), ("d", 32), ("q", 64)] {
        if m == format!("padd{w}") {
            return Some(("wrap+", b, "u"));
        }
        if m == format!("psub{w}") {
            return Some(("wrap-", b, "u"));
        }
    }
    for (w, b) in [("b", 8), ("w", 16)] {
        if m == format!("padds{w}") {
            return Some(("sat+", b, "i"));
        }
        if m == format!("psubs{w}") {
            return Some(("sat-", b, "i"));
        }
        if m == format!("paddus{w}") {
            return Some(("sat+", b, "u"));
        }
        if m == format!("psubus{w}") {
            return Some(("sat-", b, "u"));
        }
    }
    for (w, b) in [("b", 8), ("w", 16), ("d", 32)] {
        if m == format!("pcmpeq{w}") {
            return Some(("cmpeq", b, "u"));
        }
        if m == format!("pcmpgt{w}") {
            return Some(("cmpgt", b, "i"));
        }
    }
    Some(match m {
        "pmullw" => ("mullo", 16, "i"),
        "pmulhw" => ("mulhi", 16, "i"),
        "pmulhuw" => ("mulhi", 16, "u"),
        "pmaxsw" => ("max", 16, "i"),
        "pminsw" => ("min", 16, "i"),
        "pmaxub" => ("max", 8, "u"),
        "pminub" => ("min", 8, "u"),
        "pavgb" => ("avg", 8, "u"),
        "pavgw" => ("avg", 16, "u"),
        _ => return None,
    })
}

fn logic(m: &str) -> Option<&'static str> {
    Some(match m {
        "pand" | "andps" | "andpd" => "&",
        "por" | "orps" | "orpd" => "|",
        "pxor" | "xorps" | "xorpd" => "^",
        "pandn" | "andnps" | "andnpd" => "andn",
        _ => return None,
    })
}

fn shift(m: &str) -> Option<(&'static str, u32, bool)> {
    Some(match m {
        "psllw" => ("<<", 16, false),
        "pslld" => ("<<", 32, false),
        "psllq" => ("<<", 64, false),
        "psrlw" => (">>", 16, false),
        "psrld" => (">>", 32, false),
        "psrlq" => (">>", 64, false),
        "psraw" => (">>", 16, true),
        "psrad" => (">>", 32, true),
        _ => return None,
    })
}

fn pack(m: &str) -> Option<(u32, u32, &'static str)> {
    Some(match m {
        "packsswb" => (16, 8, "i"),
        "packuswb" => (16, 8, "u"),
        "packssdw" => (32, 16, "i"),
        _ => return None,
    })
}

fn punpck(m: &str) -> Option<(u32, bool)> {
    let r = m.strip_prefix("punpck")?;
    let (hi, r) = if let Some(r) = r.strip_prefix('l') {
        (false, r)
    } else if let Some(r) = r.strip_prefix('h') {
        (true, r)
    } else {
        return None;
    };
    Some((
        match r {
            "bw" => 8,
            "wd" => 16,
            "dq" => 32,
            "qdq" => 64,
            _ => return None,
        },
        hi,
    ))
}

const MOV128: [&str; 9] = ["movaps", "movups", "movapd", "movupd", "movdqa", "movdqu", "movntps", "movntpd", "movntdq"];
const NOOPS: [&str; 11] = ["emms", "femms", "sfence", "lfence", "mfence", "prefetchnta", "prefetcht0", "prefetcht1", "prefetcht2", "prefetch", "prefetchw"];
const OTHER: [&str; 67] = [
    "movss", "movsd", "movq", "movd", "movlps", "movlpd", "movhps", "movhpd", "movhlps", "movlhps", "movq2dq", "movdq2q", "movntq", "movmskps",
    "movmskpd", "pmovmskb", "pextrw", "pinsrw", "shufps", "shufpd", "pshufd", "pshuflw", "pshufhw", "pshufw", "unpcklps", "unpckhps", "unpcklpd",
    "unpckhpd", "pslldq", "psrldq", "pmaddwd", "psadbw", "sqrtps", "sqrtpd", "sqrtss", "sqrtsd", "rcpps", "rcpss", "rsqrtps", "rsqrtss", "minps",
    "maxps", "minpd", "maxpd", "minss", "maxss", "minsd", "maxsd", "ucomiss", "comiss", "ucomisd", "comisd", "cvtsi2ss", "cvtsi2sd", "cvttss2si",
    "cvttsd2si", "cvtss2si", "cvtsd2si", "cvtss2sd", "cvtsd2ss", "cvtdq2ps", "cvtps2dq", "cvttps2dq", "cvtps2pd", "cvtpd2ps", "cvtdq2pd", "cvtpi2ps",
];
const OTHER2: [&str; 11] = ["cvtps2pi", "cvttps2pi", "cvtpi2pd", "cvtpd2pi", "cvttpd2pi", "cvtpd2dq", "cvttpd2dq", "stmxcsr", "ldmxcsr", "maskmovq", "pswapd"];

fn farith(m: &str) -> Option<(&'static str, &str)> {
    if m.len() < 5 {
        return None;
    }
    let (o, w) = m.split_at(m.len() - 2);
    if !matches!(w, "ps" | "pd" | "ss" | "sd") {
        return None;
    }
    let op = match o {
        "add" => "+",
        "sub" => "-",
        "mul" => "*",
        "div" => "/",
        _ => return None,
    };
    Some((op, w))
}

fn in_all(m: &str) -> bool {
    pint(m).is_some()
        || logic(m).is_some()
        || shift(m).is_some()
        || pack(m).is_some()
        || punpck(m).is_some()
        || MOV128.contains(&m)
        || NOOPS.contains(&m)
        || OTHER.contains(&m)
        || OTHER2.contains(&m)
        || farith(m).is_some()
}

fn is3dnow(m: &str) -> bool {
    m.starts_with("pf") || matches!(m, "pi2fd" | "pi2fw" | "pf2id" | "pf2iw" | "pavgusb" | "pmulhrw" | "pswapd")
}

struct E<'l, 'a> {
    l: &'l mut Lifter<'a>,
}

type R<T> = Result<T, String>;

impl<'l, 'a> E<'l, 'a> {
    fn rn(&self, op: &Op) -> String {
        self.l.cs_reg_name(op.reg)
    }
    fn is_x(&self, op: &Op) -> bool {
        op.kind == OP_REG && self.rn(op).starts_with("xmm")
    }
    fn is_m(&self, op: &Op) -> bool {
        op.kind == OP_REG && self.rn(op).starts_with("mm")
    }
    fn idx(&self, op: &Op) -> String {
        let n = self.rn(op);
        let d = if let Some(r) = n.strip_prefix("xmm") { r } else { &n[2..] };
        d.parse::<i64>().unwrap().to_string()
    }
    fn addr(&self, op: &Op) -> String {
        self.l.fmt_mem_addr(op)
    }
    fn width(&self, op: &Op) -> u32 {
        if self.is_x(op) {
            128
        } else if self.is_m(op) {
            64
        } else {
            op.size as u32 * 8
        }
    }
    fn vread(&self, op: &Op, w: Option<u32>) -> R<String> {
        if self.is_x(op) {
            return Ok(format!("g_xmm[{}]", self.idx(op)));
        }
        if self.is_m(op) {
            return Ok(format!("v128_q(g_mm[{}])", self.idx(op)));
        }
        if op.kind == OP_MEM {
            let w = match w {
                Some(w) if w != 0 => w,
                _ => op.size as u32 * 8,
            };
            let a = self.addr(op);
            match w {
                128 => return Ok(format!("rdv128({a})")),
                64 => return Ok(format!("v128_q(rdm64({a}))")),
                32 => return Ok(format!("v128_d(rdm32({a}))")),
                _ => {}
            }
        }
        Err(format!("vread {}", op.kind))
    }
    fn vwrite(&self, op: &Op, expr: &str) -> R<String> {
        if self.is_x(op) {
            return Ok(format!("g_xmm[{}] = {expr};", self.idx(op)));
        }
        if self.is_m(op) {
            return Ok(format!("g_mm[{}] = ({expr}).u64[0];", self.idx(op)));
        }
        if op.kind == OP_MEM {
            let a = self.addr(op);
            match op.size {
                16 => return Ok(format!("wrv128({a}, {expr});")),
                8 => return Ok(format!("wrm64({a}, ({expr}).u64[0]);")),
                4 => return Ok(format!("wrm32({a}, ({expr}).u32[0]);")),
                _ => {}
            }
        }
        Err("vwrite".into())
    }
    fn ss(&self, op: &Op) -> String {
        if self.is_x(op) {
            format!("g_xmm[{}].f32[0]", self.idx(op))
        } else {
            format!("rdmf32({})", self.addr(op))
        }
    }
    fn sd(&self, op: &Op) -> String {
        if self.is_x(op) {
            format!("g_xmm[{}].f64[0]", self.idx(op))
        } else {
            format!("rdmf64({})", self.addr(op))
        }
    }
    fn rd(&self, wide: bool, op: &Op) -> String {
        if wide {
            self.sd(op)
        } else {
            self.ss(op)
        }
    }
    fn gpr_read(&self, op: &Op) -> String {
        self.l.fmt_read(op)
    }
    fn gpr_write(&self, op: &Op, v: &str) -> String {
        self.l.fmt_write(op, v) + ";"
    }

    fn emit(&mut self, insn: &Ins) -> R<Vec<String>> {
        let m = insn.mnemonic.as_str();
        let ops = &insn.ops[..];
        let d = ops.first();
        let s = ops.get(1);
        // Python raises AttributeError on a missing operand; the lift would then fail. Not expected.
        let dd = || d.expect("simd: missing operand 0");
        let ss_ = || s.expect("simd: missing operand 1");
        let one = |x: String| Ok(vec![x]);

        if is3dnow(m) {
            return one(format!("RECOMP_UNIMPL(0x{:08X}u, \"3dnow {m} {}\");", insn.address, insn.op_str));
        }
        if NOOPS.contains(&m) {
            return one(format!("/* {m} */"));
        }
        if m == "stmxcsr" {
            return one(format!("MEM32({}) = g_mxcsr;", self.addr(dd())));
        }
        if m == "ldmxcsr" {
            return one(format!("g_mxcsr = MEM32({});", self.addr(dd())));
        }
        if MOV128.contains(&m) {
            let v = self.vread(ss_(), Some(128))?;
            return one(self.vwrite(dd(), &v)?);
        }
        if m == "movss" || m == "movsd" {
            let wide = m == "movsd";
            let (d, s) = (dd(), ss_());
            if self.is_x(d) && self.is_x(s) {
                return one(if !wide {
                    format!("{} = {};", self.ss(d), self.ss(s))
                } else {
                    format!("g_xmm[{}].u64[0] = g_xmm[{}].u64[0];", self.idx(d), self.idx(s))
                });
            }
            if self.is_x(d) {
                if wide {
                    return one(format!("g_xmm[{}] = v128_q(rdm64({}));", self.idx(d), self.addr(s)));
                }
                return one(format!("g_xmm[{}] = v128_d(rdm32({}));", self.idx(d), self.addr(s)));
            }
            if wide {
                return one(format!("wrm64({}, g_xmm[{}].u64[0]);", self.addr(d), self.idx(s)));
            }
            return one(format!("wrm32({}, g_xmm[{}].u32[0]);", self.addr(d), self.idx(s)));
        }
        if m == "movd" {
            let (d, s) = (dd(), ss_());
            if self.is_x(d) || self.is_m(d) {
                let v = if s.kind == OP_REG { self.gpr_read(s) } else { format!("rdm32({})", self.addr(s)) };
                if self.is_x(d) {
                    return one(format!("g_xmm[{}] = v128_d((uint32_t)({v}));", self.idx(d)));
                }
                return one(format!("g_mm[{}] = (uint64_t)(uint32_t)({v});", self.idx(d)));
            }
            let src = if self.is_x(s) { format!("g_xmm[{}].u32[0]", self.idx(s)) } else { format!("(uint32_t)g_mm[{}]", self.idx(s)) };
            if d.kind == OP_MEM {
                return one(format!("wrm32({}, {src});", self.addr(d)));
            }
            return one(self.gpr_write(d, &src));
        }
        if m == "movq" || m == "movntq" {
            let (d, s) = (dd(), ss_());
            let src = if self.is_x(s) {
                format!("g_xmm[{}].u64[0]", self.idx(s))
            } else if self.is_m(s) {
                format!("g_mm[{}]", self.idx(s))
            } else {
                format!("rdm64({})", self.addr(s))
            };
            if self.is_x(d) {
                return one(format!("g_xmm[{}] = v128_q({src});", self.idx(d)));
            }
            if self.is_m(d) {
                return one(format!("g_mm[{}] = {src};", self.idx(d)));
            }
            return one(format!("wrm64({}, {src});", self.addr(d)));
        }
        if m == "movq2dq" {
            return one(format!("g_xmm[{}] = v128_q(g_mm[{}]);", self.idx(dd()), self.idx(ss_())));
        }
        if m == "movdq2q" {
            return one(format!("g_mm[{}] = g_xmm[{}].u64[0];", self.idx(dd()), self.idx(ss_())));
        }
        if matches!(m, "movlps" | "movlpd" | "movhps" | "movhpd") {
            let lane = if m.as_bytes()[3] == b'h' { 1 } else { 0 };
            let (d, s) = (dd(), ss_());
            if self.is_x(d) {
                return one(format!("g_xmm[{}].u64[{lane}] = rdm64({});", self.idx(d), self.addr(s)));
            }
            return one(format!("wrm64({}, g_xmm[{}].u64[{lane}]);", self.addr(d), self.idx(s)));
        }
        if m == "movhlps" {
            return one(format!("g_xmm[{}].u64[0] = g_xmm[{}].u64[1];", self.idx(dd()), self.idx(ss_())));
        }
        if m == "movlhps" {
            return one(format!("g_xmm[{}].u64[1] = g_xmm[{}].u64[0];", self.idx(dd()), self.idx(ss_())));
        }
        if matches!(m, "pmovmskb" | "movmskps" | "movmskpd") {
            let (d, s) = (dd(), ss_());
            let w = self.width(s);
            let (lane, bits) = match m {
                "pmovmskb" => ("u8", 8),
                "movmskps" => ("u32", 32),
                _ => ("u64", 64),
            };
            let n = w / bits;
            let expr = (0..n).map(|i| format!("((uint32_t)((_s.{lane}[{i}] >> {}) & 1u) << {i})", bits - 1)).collect::<Vec<_>>().join(" | ");
            return one(format!("{{ V128 _s = {}; {} }}", self.vread(s, None)?, self.gpr_write(d, &expr)));
        }
        if m == "pextrw" {
            let (d, s) = (dd(), ss_());
            let i = ops[2].imm & if self.is_x(s) { 7 } else { 3 };
            return one(format!("{{ V128 _s = {}; {} }}", self.vread(s, None)?, self.gpr_write(d, &format!("(uint32_t)_s.u16[{i}]"))));
        }
        if m == "pinsrw" {
            let (d, s) = (dd(), ss_());
            let i = ops[2].imm & if self.is_x(d) { 7 } else { 3 };
            let v = if s.kind == OP_REG { self.gpr_read(s) } else { format!("MEM16({})", self.addr(s)) };
            return one(format!("{{ V128 _d = {}; _d.u16[{i}] = (uint16_t)({v}); {} }}", self.vread(d, None)?, self.vwrite(d, "_d")?));
        }
        if let Some(op) = logic(m) {
            let (d, s) = (dd(), ss_());
            let body = if op == "andn" {
                "_d.u64[0] = ~_d.u64[0] & _s.u64[0]; _d.u64[1] = ~_d.u64[1] & _s.u64[1];".to_string()
            } else {
                format!("_d.u64[0] {op}= _s.u64[0]; _d.u64[1] {op}= _s.u64[1];")
            };
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; {body} {} }}",
                self.vread(s, Some(self.width(d)))?,
                self.vread(d, None)?,
                self.vwrite(d, "_d")?
            ));
        }
        if let Some((kind, bits, sg)) = pint(m) {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let n = w / bits;
            let t = format!("{sg}{bits}");
            let ut = format!("uint{bits}_t");
            let sat = format!("simd_sat_{sg}{bits}");
            let mut parts = Vec::new();
            for i in 0..n {
                let (a, b) = (format!("_d.{t}[{i}]"), format!("_s.{t}[{i}]"));
                let r = format!("_r.u{bits}[{i}]");
                parts.push(match kind {
                    "wrap+" => format!("{r} = ({ut})(_d.u{bits}[{i}] + _s.u{bits}[{i}]);"),
                    "wrap-" => format!("{r} = ({ut})(_d.u{bits}[{i}] - _s.u{bits}[{i}]);"),
                    "sat+" => format!("{r} = ({ut}){sat}((int32_t){a} + (int32_t){b});"),
                    "sat-" => format!("{r} = ({ut}){sat}((int32_t){a} - (int32_t){b});"),
                    "cmpeq" => format!("{r} = ({a} == {b}) ? ({ut})~({ut})0 : 0;"),
                    "cmpgt" => format!("{r} = ({a} > {b}) ? ({ut})~({ut})0 : 0;"),
                    "mullo" => format!("{r} = ({ut})((int32_t){a} * (int32_t){b});"),
                    "mulhi" => {
                        let ct = if sg == "i" { "int32_t" } else { "uint32_t" };
                        format!("{r} = ({ut})((({ct}){a} * ({ct}){b}) >> 16);")
                    }
                    "max" => format!("{r} = ({ut})({a} > {b} ? {a} : {b});"),
                    "min" => format!("{r} = ({ut})({a} < {b} ? {a} : {b});"),
                    _ => format!("{r} = ({ut})(((uint32_t){a} + (uint32_t){b} + 1u) >> 1);"),
                });
            }
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {} {} }}",
                self.vread(s, Some(w))?,
                self.vread(d, None)?,
                parts.join(" "),
                self.vwrite(d, "_r")?
            ));
        }
        if m == "pmaddwd" {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let n = w / 32;
            let parts = (0..n)
                .map(|i| {
                    format!(
                        "_r.i32[{i}] = (int32_t)((int32_t)_d.i16[{}] * _s.i16[{}] + (int32_t)_d.i16[{}] * _s.i16[{}]);",
                        2 * i,
                        2 * i,
                        2 * i + 1,
                        2 * i + 1
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {parts} {} }}",
                self.vread(s, Some(w))?,
                self.vread(d, None)?,
                self.vwrite(d, "_r")?
            ));
        }
        if m == "psadbw" {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let mut parts = Vec::new();
            for g in 0..w / 64 {
                let sm = (0..8).map(|i| format!("(uint32_t)abs((int)_d.u8[{}] - (int)_s.u8[{}])", g * 8 + i, g * 8 + i)).collect::<Vec<_>>().join(" + ");
                parts.push(format!("_r.u64[{g}] = (uint64_t)({sm});"));
            }
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {} {} }}",
                self.vread(s, Some(w))?,
                self.vread(d, None)?,
                parts.join(" "),
                self.vwrite(d, "_r")?
            ));
        }
        if let Some((sbits, dbits, sg)) = pack(m) {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let half = w / sbits;
            let sat = format!("simd_sat_{sg}{dbits}");
            let mut parts = Vec::new();
            for j in 0..half {
                parts.push(format!("_r.u{dbits}[{j}] = (uint{dbits}_t){sat}((int32_t)_d.i{sbits}[{j}]);"));
            }
            for j in 0..half {
                parts.push(format!("_r.u{dbits}[{}] = (uint{dbits}_t){sat}((int32_t)_s.i{sbits}[{j}]);", half + j));
            }
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {} {} }}",
                self.vread(s, Some(w))?,
                self.vread(d, None)?,
                parts.join(" "),
                self.vwrite(d, "_r")?
            ));
        }
        if let Some((bits, hi)) = punpck(m) {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let n = w / bits;
            let base = if hi { n / 2 } else { 0 };
            let parts = (0..n / 2)
                .map(|i| format!("_r.u{bits}[{}] = _d.u{bits}[{}]; _r.u{bits}[{}] = _s.u{bits}[{}];", 2 * i, base + i, 2 * i + 1, base + i))
                .collect::<Vec<_>>()
                .join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {parts} {} }}",
                self.vread(s, Some(w))?,
                self.vread(d, None)?,
                self.vwrite(d, "_r")?
            ));
        }
        if let Some((op, bits, arith)) = shift(m) {
            let (d, s) = (dd(), ss_());
            let w = self.width(d);
            let n = w / bits;
            let cnt = if s.kind == OP_IMM {
                format!("uint64_t _n = {}u;", s.imm & 0xFF)
            } else {
                format!("uint64_t _n = ({}).u64[0];", self.vread(s, Some(w))?)
            };
            let body = if arith {
                format!("for (_i = 0; _i < {n}; _i++) _d.i{bits}[_i] = (int{bits}_t)(_d.i{bits}[_i] >> (_n > {}u ? {}u : (unsigned)_n));", bits - 1, bits - 1)
            } else {
                format!("for (_i = 0; _i < {n}; _i++) _d.u{bits}[_i] = _n > {}u ? 0 : (uint{bits}_t)(_d.u{bits}[_i] {op} (unsigned)_n);", bits - 1)
            };
            return one(format!("{{ {cnt} int _i; V128 _d = {}; {body} {} }}", self.vread(d, None)?, self.vwrite(d, "_d")?));
        }
        if m == "pslldq" || m == "psrldq" {
            let (d, s) = (dd(), ss_());
            let k = (s.imm & 0xFF).min(16);
            let pick = if m == "pslldq" { format!("(_i >= {k}) ? _d.u8[_i - {k}] : 0") } else { format!("(_i + {k} < 16) ? _d.u8[_i + {k}] : 0") };
            return one(format!(
                "{{ V128 _d = {}, _t; int _i; for (_i = 0; _i < 16; _i++) _t.u8[_i] = {pick}; {} }}",
                self.vread(d, None)?,
                self.vwrite(d, "_t")?
            ));
        }
        if matches!(m, "shufps" | "shufpd" | "pshufd" | "pshuflw" | "pshufhw" | "pshufw") {
            let (d, s) = (dd(), ss_());
            let imm = ops[2].imm & 0xFF;
            let body = match m {
                "shufpd" => format!("_r.u64[0] = _d.u64[{}]; _r.u64[1] = _s.u64[{}];", imm & 1, (imm >> 1) & 1),
                "shufps" => (0..4).map(|i| format!("_r.u32[{i}] = {}.u32[{}];", if i < 2 { "_d" } else { "_s" }, (imm >> (2 * i)) & 3)).collect::<Vec<_>>().join(" "),
                "pshufd" => (0..4).map(|i| format!("_r.u32[{i}] = _s.u32[{}];", (imm >> (2 * i)) & 3)).collect::<Vec<_>>().join(" "),
                "pshufw" => (0..4).map(|i| format!("_r.u16[{i}] = _s.u16[{}];", (imm >> (2 * i)) & 3)).collect::<Vec<_>>().join(" "),
                _ => {
                    let b = if m == "pshufhw" { 4 } else { 0 };
                    let keep = if b != 0 { 0 } else { 1 };
                    format!("_r.u64[{keep}] = _s.u64[{keep}]; ")
                        + &(0..4).map(|i| format!("_r.u16[{}] = _s.u16[{}];", b + i, b + ((imm >> (2 * i)) & 3))).collect::<Vec<_>>().join(" ")
                }
            };
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r = _d; {body} {} }}",
                self.vread(s, Some(self.width(d)))?,
                self.vread(d, None)?,
                self.vwrite(d, "_r")?
            ));
        }
        if matches!(m, "unpcklps" | "unpckhps" | "unpcklpd" | "unpckhpd") {
            let (d, s) = (dd(), ss_());
            let lo = m.as_bytes()[5] == b'l';
            let body = if m.ends_with("pd") {
                let k = if lo { 0 } else { 1 };
                format!("_r.u64[0] = _d.u64[{k}]; _r.u64[1] = _s.u64[{k}];")
            } else {
                let (a, b) = if lo { (0, 1) } else { (2, 3) };
                format!("_r.u32[0] = _d.u32[{a}]; _r.u32[1] = _s.u32[{a}]; _r.u32[2] = _d.u32[{b}]; _r.u32[3] = _s.u32[{b}];")
            };
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r; {body} {} }}",
                self.vread(s, Some(128))?,
                self.vread(d, None)?,
                self.vwrite(d, "_r")?
            ));
        }
        if let Some((op, w)) = farith(m) {
            let (d, s) = (dd(), ss_());
            if w == "ss" || w == "sd" {
                let wide = w == "sd";
                let ct = if wide { "double" } else { "float" };
                return one(format!("{{ {ct} _b = {}; {} = ({ct})({} {op} _b); }}", self.rd(wide, s), self.rd(wide, d), self.rd(wide, d)));
            }
            let (lane, n) = if w == "pd" { ("f64", 2) } else { ("f32", 4) };
            let body = (0..n).map(|i| format!("_d.{lane}[{i}] = _d.{lane}[{i}] {op} _s.{lane}[{i}];")).collect::<Vec<_>>().join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; {body} {} }}",
                self.vread(s, Some(128))?,
                self.vread(d, None)?,
                self.vwrite(d, "_d")?
            ));
        }
        if matches!(m, "sqrtss" | "sqrtsd" | "rcpss" | "rsqrtss") {
            let (d, s) = (dd(), ss_());
            let wide = m == "sqrtsd";
            let f = match m {
                "sqrtss" => "sqrtf(_b)",
                "sqrtsd" => "sqrt(_b)",
                "rcpss" => "1.0f / _b",
                _ => "1.0f / sqrtf(_b)",
            };
            let ct = if wide { "double" } else { "float" };
            return one(format!("{{ {ct} _b = {}; {} = {f}; }}", self.rd(wide, s), self.rd(wide, d)));
        }
        if matches!(m, "sqrtps" | "sqrtpd" | "rcpps" | "rsqrtps") {
            let (d, s) = (dd(), ss_());
            let (lane, n) = if m == "sqrtpd" { ("f64", 2) } else { ("f32", 4) };
            let body = (0..n)
                .map(|i| {
                    let f = match m {
                        "sqrtps" => format!("sqrtf(_s.f32[{i}])"),
                        "sqrtpd" => format!("sqrt(_s.f64[{i}])"),
                        "rcpps" => format!("1.0f / _s.f32[{i}]"),
                        _ => format!("1.0f / sqrtf(_s.f32[{i}])"),
                    };
                    format!("_d.{lane}[{i}] = {f};")
                })
                .collect::<Vec<_>>()
                .join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; {body} {} }}",
                self.vread(s, Some(128))?,
                self.vread(d, None)?,
                self.vwrite(d, "_d")?
            ));
        }
        if matches!(m, "minps" | "maxps" | "minpd" | "maxpd" | "minss" | "maxss" | "minsd" | "maxsd") {
            let (d, s) = (dd(), ss_());
            let cmp = if m.starts_with("min") { "<" } else { ">" };
            let w = &m[m.len() - 2..];
            if w == "ss" || w == "sd" {
                let wide = w == "sd";
                let ct = if wide { "double" } else { "float" };
                return one(format!("{{ {ct} _a = {}, _b = {}; {} = (_a {cmp} _b) ? _a : _b; }}", self.rd(wide, d), self.rd(wide, s), self.rd(wide, d)));
            }
            let (lane, n) = if w == "pd" { ("f64", 2) } else { ("f32", 4) };
            let body = (0..n)
                .map(|i| format!("_d.{lane}[{i}] = (_d.{lane}[{i}] {cmp} _s.{lane}[{i}]) ? _d.{lane}[{i}] : _s.{lane}[{i}];"))
                .collect::<Vec<_>>()
                .join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; {body} {} }}",
                self.vread(s, Some(128))?,
                self.vread(d, None)?,
                self.vwrite(d, "_d")?
            ));
        }
        if matches!(m, "ucomiss" | "comiss" | "ucomisd" | "comisd") {
            let (d, s) = (dd(), ss_());
            let wide = m.ends_with("sd");
            self.l.flag_state = Some(("eflags", "_flag_a, _flag_b"));
            self.l.flag_seq += 1;
            return one(format!(
                "_flag_a = simd_comi_eflags((double)({}), (double)({})); _flag_b = 0; _flag_k = FK_EFLAGS; _cf = _flag_a & 1u;",
                self.rd(wide, d),
                self.rd(wide, s)
            ));
        }
        if let Some((p, w)) = cmp_re(m) {
            let (d, s) = (dd(), ss_());
            if w == "ss" || w == "sd" {
                let wide = w == "sd";
                let (ct, lane, ones) = if wide { ("double", "u64", "~(uint64_t)0") } else { ("float", "u32", "0xFFFFFFFFu") };
                return one(format!("{{ {ct} _a = {}, _b = {}; g_xmm[{}].{lane}[0] = {p} ? {ones} : 0; }}", self.rd(wide, d), self.rd(wide, s), self.idx(d)));
            }
            let (ct, lane, il, n, ones) = if w == "pd" { ("double", "f64", "u64", 2, "~(uint64_t)0") } else { ("float", "f32", "u32", 4, "0xFFFFFFFFu") };
            let body = (0..n).map(|i| format!("{{ {ct} _a = _d.{lane}[{i}], _b = _s.{lane}[{i}]; _r.{il}[{i}] = {p} ? {ones} : 0; }}")).collect::<Vec<_>>().join(" ");
            return one(format!(
                "{{ V128 _s = {}; V128 _d = {}; V128 _r; {body} {} }}",
                self.vread(s, Some(128))?,
                self.vread(d, None)?,
                self.vwrite(d, "_r")?
            ));
        }
        if m == "cvtsi2ss" || m == "cvtsi2sd" {
            let (d, s) = (dd(), ss_());
            let v = if s.kind == OP_REG { self.gpr_read(s) } else { format!("rdm32({})", self.addr(s)) };
            let wide = m.ends_with("sd");
            let ct = if wide { "double" } else { "float" };
            return one(format!("{} = ({ct})(int32_t)({v});", self.rd(wide, d)));
        }
        if matches!(m, "cvttss2si" | "cvttsd2si" | "cvtss2si" | "cvtsd2si") {
            let (d, s) = (dd(), ss_());
            let wide = m.contains("sd2");
            let f = if m.starts_with("cvtt") { "simd_cvtt_i32" } else { "simd_cvt_i32" };
            return one(self.gpr_write(d, &format!("(uint32_t){f}((double)({}))", self.rd(wide, s))));
        }
        if m == "cvtss2sd" {
            return one(format!("{{ float _b = {}; g_xmm[{}].f64[0] = (double)_b; }}", self.ss(ss_()), self.idx(dd())));
        }
        if m == "cvtsd2ss" {
            return one(format!("{{ double _b = {}; g_xmm[{}].f32[0] = (float)_b; }}", self.sd(ss_()), self.idx(dd())));
        }
        if matches!(m, "cvtdq2ps" | "cvtps2dq" | "cvttps2dq") {
            let (d, s) = (dd(), ss_());
            let body = if m == "cvtdq2ps" {
                (0..4).map(|i| format!("_d.f32[{i}] = (float)_s.i32[{i}];")).collect::<Vec<_>>().join(" ")
            } else {
                let f = if m == "cvttps2dq" { "simd_cvtt_i32" } else { "simd_cvt_i32" };
                (0..4).map(|i| format!("_d.i32[{i}] = {f}((double)_s.f32[{i}]);")).collect::<Vec<_>>().join(" ")
            };
            let x = self.idx(d);
            return one(format!("{{ V128 _s = {}; V128 _d = g_xmm[{x}]; {body} g_xmm[{x}] = _d; }}", self.vread(s, Some(128))?));
        }
        if m == "cvtps2pd" || m == "cvtdq2pd" {
            let (d, s) = (dd(), ss_());
            let src = if s.kind == OP_MEM { self.vread(s, Some(64))? } else { self.vread(s, None)? };
            let body = if m == "cvtps2pd" { "_d.f64[0] = _s.f32[0]; _d.f64[1] = _s.f32[1];" } else { "_d.f64[0] = _s.i32[0]; _d.f64[1] = _s.i32[1];" };
            return one(format!("{{ V128 _s = {src}; V128 _d; {body} g_xmm[{}] = _d; }}", self.idx(d)));
        }
        if matches!(m, "cvtpd2ps" | "cvtpd2dq" | "cvttpd2dq") {
            let (d, s) = (dd(), ss_());
            let body = if m == "cvtpd2ps" {
                "_d.f32[0] = (float)_s.f64[0]; _d.f32[1] = (float)_s.f64[1];".to_string()
            } else {
                let f = if m.starts_with("cvtt") { "simd_cvtt_i32" } else { "simd_cvt_i32" };
                format!("_d.i32[0] = {f}(_s.f64[0]); _d.i32[1] = {f}(_s.f64[1]);")
            };
            return one(format!("{{ V128 _s = {}; V128 _d; {body} _d.u64[1] = 0; g_xmm[{}] = _d; }}", self.vread(s, Some(128))?, self.idx(d)));
        }
        if m == "cvtpi2ps" {
            let (d, s) = (dd(), ss_());
            let x = self.idx(d);
            return one(format!("{{ V128 _s = {}; g_xmm[{x}].f32[0] = (float)_s.i32[0]; g_xmm[{x}].f32[1] = (float)_s.i32[1]; }}", self.vread(s, Some(64))?));
        }
        if m == "cvtpi2pd" {
            let (d, s) = (dd(), ss_());
            let x = self.idx(d);
            return one(format!("{{ V128 _s = {}; g_xmm[{x}].f64[0] = _s.i32[0]; g_xmm[{x}].f64[1] = _s.i32[1]; }}", self.vread(s, Some(64))?));
        }
        if m == "cvtps2pi" || m == "cvttps2pi" {
            let (d, s) = (dd(), ss_());
            let f = if m.starts_with("cvtt") { "simd_cvtt_i32" } else { "simd_cvt_i32" };
            let src = if s.kind == OP_MEM { self.vread(s, Some(64))? } else { self.vread(s, None)? };
            return one(format!(
                "{{ V128 _s = {src}; V128 _d; _d.i32[0] = {f}((double)_s.f32[0]); _d.i32[1] = {f}((double)_s.f32[1]); g_mm[{}] = _d.u64[0]; }}",
                self.idx(d)
            ));
        }
        if m == "cvtpd2pi" || m == "cvttpd2pi" {
            let (d, s) = (dd(), ss_());
            let f = if m.starts_with("cvtt") { "simd_cvtt_i32" } else { "simd_cvt_i32" };
            return one(format!(
                "{{ V128 _s = {}; V128 _d; _d.i32[0] = {f}(_s.f64[0]); _d.i32[1] = {f}(_s.f64[1]); g_mm[{}] = _d.u64[0]; }}",
                self.vread(s, Some(128))?,
                self.idx(d)
            ));
        }
        if m == "maskmovq" {
            let (d, s) = (dd(), ss_());
            return one(format!(
                "{{ V128 _s = {}, _k = {}; int _i; for (_i = 0; _i < 8; _i++) if (_k.u8[_i] & 0x80) MEM8(edi + _i) = _s.u8[_i]; }}",
                self.vread(d, None)?,
                self.vread(s, None)?
            ));
        }
        Err(m.to_string())
    }
}

pub fn handles(l: &mut Lifter, insn: &Ins) -> bool {
    let m = insn.mnemonic.as_str();
    if m.starts_with("rep ") || m.starts_with("repne ") {
        return false;
    }
    let e = E { l };
    let anyx = insn.ops.iter().any(|o| e.is_x(o));
    if m == "movsd" || m == "cmpsd" {
        return anyx;
    }
    if cmp_re(m).is_some() {
        return anyx;
    }
    if is3dnow(m) || m == "femms" {
        return true;
    }
    in_all(m)
}

pub fn emit(l: &mut Lifter, insn: &Ins) -> Vec<String> {
    let mut e = E { l };
    match e.emit(insn) {
        Ok(v) => v,
        Err(msg) => vec![format!("RECOMP_UNIMPL(0x{:08X}u, \"{} {} ({msg})\");", insn.address, insn.mnemonic, insn.op_str)],
    }
}

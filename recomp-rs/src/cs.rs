//! Thin capstone 5.0.7 wrapper (capstone-sys), x86-32.
//!
//! Python decodes with `md.disasm(code, va, count=...)`, i.e. cs_disasm, and stops at the first byte that
//! is not an instruction. `Decoder::each` walks a buffer with cs_disasm_iter, which decodes the same
//! instructions in the same order.

use capstone_sys as cs;
use std::ffi::CStr;

pub struct Decoder {
    handle: cs::csh,
    insn: *mut cs::cs_insn,
    detail: bool,
}

pub const OP_REG: u32 = 1;
pub const OP_IMM: u32 = 2;
pub const OP_MEM: u32 = 3;

#[derive(Clone, Copy, Debug)]
pub struct Op {
    pub kind: u32,
    pub reg: u32,
    pub imm: i64,
    pub base: u32,
    pub index: u32,
    pub scale: i32,
    pub disp: i64,
    pub segment: u32,
    pub size: u8,
}

/// One decoded instruction, borrowed from the decoder until the next one.
pub struct Insn<'a> {
    raw: &'a cs::cs_insn,
    detail: bool,
}

impl<'a> Insn<'a> {
    #[inline]
    pub fn address(&self) -> u32 {
        self.raw.address as u32
    }
    #[inline]
    pub fn size(&self) -> u32 {
        self.raw.size as u32
    }
    #[inline]
    pub fn id(&self) -> u32 {
        self.raw.id
    }
    pub fn mnemonic(&self) -> &'a str {
        unsafe { CStr::from_ptr(self.raw.mnemonic.as_ptr()) }.to_str().unwrap_or("")
    }
    pub fn op_str(&self) -> &'a str {
        unsafe { CStr::from_ptr(self.raw.op_str.as_ptr()) }.to_str().unwrap_or("")
    }
    pub fn bytes(&self) -> &'a [u8] {
        &self.raw.bytes[..self.raw.size as usize]
    }
    /// The x86 operands (empty without detail).
    pub fn ops(&self) -> Vec<Op> {
        let mut out = Vec::new();
        if !self.detail || self.raw.detail.is_null() {
            return out;
        }
        unsafe {
            let x = &(*self.raw.detail).__bindgen_anon_1.x86;
            for k in 0..x.op_count as usize {
                let o = &x.operands[k];
                let kind = o.type_ as u32;
                let mut op = Op { kind, reg: 0, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: o.size };
                match kind {
                    OP_REG => op.reg = o.__bindgen_anon_1.reg as u32,
                    OP_IMM => op.imm = o.__bindgen_anon_1.imm,
                    OP_MEM => {
                        let m = o.__bindgen_anon_1.mem;
                        op.base = m.base as u32;
                        op.index = m.index as u32;
                        op.scale = m.scale;
                        op.disp = m.disp;
                        op.segment = m.segment as u32;
                    }
                    _ => {}
                }
                out.push(op);
            }
        }
        out
    }
}

impl Decoder {
    pub fn new(detail: bool) -> Decoder {
        let mut h: cs::csh = 0;
        unsafe {
            let err = cs::cs_open(cs::cs_arch::CS_ARCH_X86, cs::cs_mode::CS_MODE_32, &mut h);
            assert_eq!(err, cs::cs_err::CS_ERR_OK, "cs_open");
            if detail {
                cs::cs_option(h, cs::cs_opt_type::CS_OPT_DETAIL, cs::cs_opt_value::CS_OPT_ON as usize);
            }
            let insn = cs::cs_malloc(h);
            Decoder { handle: h, insn, detail }
        }
    }

    /// capstone's name of a register ("xmm3", "mm0", "eax")
    pub fn reg_name(&self, reg: u32) -> String {
        unsafe {
            let p = cs::cs_reg_name(self.handle, reg);
            if p.is_null() {
                return String::new();
            }
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }

    /// Decode `code` at `va` one instruction at a time; `f` returns false to stop.
    pub fn each<F: FnMut(&Insn) -> bool>(&mut self, code: &[u8], va: u32, mut f: F) {
        let mut p = code.as_ptr();
        let mut n = code.len();
        let mut a = va as u64;
        unsafe {
            while n > 0 && cs::cs_disasm_iter(self.handle, &mut p, &mut n, &mut a, self.insn) {
                let i = Insn { raw: &*self.insn, detail: self.detail };
                if !f(&i) {
                    return;
                }
            }
        }
    }

    /// The first instruction of `code`, if it decodes.
    pub fn one<R, F: FnOnce(&Insn) -> R>(&mut self, code: &[u8], va: u32, f: F) -> Option<R> {
        let mut p = code.as_ptr();
        let mut n = code.len();
        let mut a = va as u64;
        unsafe {
            if n > 0 && cs::cs_disasm_iter(self.handle, &mut p, &mut n, &mut a, self.insn) {
                Some(f(&Insn { raw: &*self.insn, detail: self.detail }))
            } else {
                None
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            cs::cs_free(self.insn, 1);
            cs::cs_close(&mut self.handle);
        }
    }
}

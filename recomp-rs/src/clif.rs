//! SPIKE (feature "clif", not part of the lift): how fast Cranelift turns lifted x86 code into aarch64, compared
//! with clang on the generated C. Real catalogue functions are translated the way lift.rs writes C: the eight
//! registers as variables (read from the CPU state at entry, written back around calls and at returns), lazy
//! flag snapshots (_flag_a/_flag_b/_flag_k), guest memory at base + 32-bit address. The code is compiled but
//! never run: conditions assume the last flag write was a compare, calls and jumps out of the function are
//! approximated. Functions with an instruction the spike does not cover (x87, SSE, string ops...) are skipped
//! and counted.

use crate::catalog::Catalog;
use crate::cs::{Decoder, OP_IMM, OP_MEM, OP_REG};
use crate::fx::FxMap;
use crate::lift::{reg16, reg32, reg8h, reg8l, Ins, LFunc};
use crate::pe::Pe;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{types, AbiParam, Block, InstBuilder, MemFlagsData, Signature, UserFuncName, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{ir, Context};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use std::time::Instant;

const I32: ir::Type = types::I32;
const I64: ir::Type = types::I64;

fn reg_index(name: &str) -> usize {
    ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"].iter().position(|&n| n == name).unwrap()
}

struct Tr<'a, 'b> {
    b: FunctionBuilder<'a>,
    regs: [Variable; 8],
    fa: Variable,
    fb: Variable,
    fk: Variable,
    ctx: Value,
    base: Value,
    blocks: &'b FxMap<u32, Block>,
    callee: ir::SigRef,
    mf: MemFlagsData,
}

#[derive(Debug)]
struct Unsupported;

impl<'a, 'b> Tr<'a, 'b> {
    fn get(&mut self, r: usize) -> Value {
        self.b.use_var(self.regs[r])
    }
    fn set(&mut self, r: usize, v: Value) {
        self.b.def_var(self.regs[r], v)
    }
    fn addr(&mut self, o: &crate::cs::Op) -> Result<Value, Unsupported> {
        if o.segment != 0 {
            return Err(Unsupported); // fs:/gs: (TEB) not in the spike
        }
        let mut a = self.b.ins().iconst(I32, o.disp & 0xFFFF_FFFF);
        if o.base != 0 {
            let r = reg32(o.base).ok_or(Unsupported)?;
            let v = self.get(reg_index(r));
            a = self.b.ins().iadd(a, v);
        }
        if o.index != 0 {
            let r = reg32(o.index).ok_or(Unsupported)?;
            let mut v = self.get(reg_index(r));
            if o.scale > 1 {
                v = self.b.ins().imul_imm(v, o.scale as i64);
            }
            a = self.b.ins().iadd(a, v);
        }
        Ok(a)
    }
    fn host(&mut self, a: Value) -> Value {
        let w = self.b.ins().uextend(I64, a);
        self.b.ins().iadd(self.base, w)
    }
    fn ty(bits: u32) -> ir::Type {
        match bits {
            8 => types::I8,
            16 => types::I16,
            _ => I32,
        }
    }
    /// read an operand, zero-extended to 32 bits
    fn read(&mut self, o: &crate::cs::Op) -> Result<Value, Unsupported> {
        let bits = crate::lift::op_bits(o);
        match o.kind {
            OP_IMM => Ok(self.b.ins().iconst(I32, o.imm & 0xFFFF_FFFF)),
            OP_REG => {
                if let Some(r) = reg32(o.reg) {
                    Ok(self.get(reg_index(r)))
                } else if let Some(r) = reg16(o.reg) {
                    let v = self.get(reg_index(r));
                    Ok(self.b.ins().band_imm(v, 0xFFFF))
                } else if let Some(r) = reg8l(o.reg) {
                    let v = self.get(reg_index(r));
                    Ok(self.b.ins().band_imm(v, 0xFF))
                } else if let Some(r) = reg8h(o.reg) {
                    let v = self.get(reg_index(r));
                    let s = self.b.ins().ushr_imm(v, 8);
                    Ok(self.b.ins().band_imm(s, 0xFF))
                } else {
                    Err(Unsupported)
                }
            }
            OP_MEM => {
                let a = self.addr(o)?;
                let h = self.host(a);
                let t = Self::ty(bits);
                let v = self.b.ins().load(t, self.mf, h, 0);
                Ok(if t == I32 { v } else { self.b.ins().uextend(I32, v) })
            }
            _ => Err(Unsupported),
        }
    }
    fn write(&mut self, o: &crate::cs::Op, v: Value) -> Result<(), Unsupported> {
        let bits = crate::lift::op_bits(o);
        match o.kind {
            OP_REG => {
                if let Some(r) = reg32(o.reg) {
                    self.set(reg_index(r), v);
                } else {
                    let (r, mask, sh) = if let Some(r) = reg16(o.reg) {
                        (r, 0xFFFFi64, 0)
                    } else if let Some(r) = reg8l(o.reg) {
                        (r, 0xFF, 0)
                    } else if let Some(r) = reg8h(o.reg) {
                        (r, 0xFF, 8)
                    } else {
                        return Err(Unsupported);
                    };
                    let i = reg_index(r);
                    let old = self.get(i);
                    let keep = self.b.ins().band_imm(old, !(mask << sh) & 0xFFFF_FFFF);
                    let mut nv = self.b.ins().band_imm(v, mask);
                    if sh > 0 {
                        nv = self.b.ins().ishl_imm(nv, sh);
                    }
                    let r2 = self.b.ins().bor(keep, nv);
                    self.set(i, r2);
                }
                Ok(())
            }
            OP_MEM => {
                let a = self.addr(o)?;
                let h = self.host(a);
                let t = Self::ty(bits);
                let v = if t == I32 { v } else { self.b.ins().ireduce(t, v) };
                self.b.ins().store(self.mf, v, h, 0);
                Ok(())
            }
            _ => Err(Unsupported),
        }
    }
    fn flags(&mut self, a: Value, b: Value, k: i64) {
        self.b.def_var(self.fa, a);
        self.b.def_var(self.fb, b);
        let kv = self.b.ins().iconst(I32, k);
        self.b.def_var(self.fk, kv);
    }
    fn regs_out(&mut self) {
        for i in 0..8 {
            let v = self.get(i);
            self.b.ins().store(self.mf, v, self.ctx, (i * 4) as i32);
        }
        for (k, var) in [(32, self.fa), (36, self.fb), (40, self.fk)] {
            let v = self.b.use_var(var);
            self.b.ins().store(self.mf, v, self.ctx, k);
        }
    }
    fn regs_in(&mut self) {
        for i in 0..8 {
            let v = self.b.ins().load(I32, self.mf, self.ctx, (i * 4) as i32);
            self.set(i, v);
        }
        for (k, var) in [(32, self.fa), (36, self.fb), (40, self.fk)] {
            let v = self.b.ins().load(I32, self.mf, self.ctx, k);
            self.b.def_var(var, v);
        }
    }
    fn push(&mut self, v: Value) {
        let sp = self.get(4);
        let sp = self.b.ins().iadd_imm(sp, -4);
        self.set(4, sp);
        let h = self.host(sp);
        self.b.ins().store(self.mf, v, h, 0);
    }
    fn pop(&mut self) -> Value {
        let sp = self.get(4);
        let h = self.host(sp);
        let v = self.b.ins().load(I32, self.mf, h, 0);
        let sp = self.b.ins().iadd_imm(sp, 4);
        self.set(4, sp);
        v
    }
    /// a call: registers out, an indirect call through the dispatch slot (the target's VA in the CPU state), back in
    fn call(&mut self, target: Value) {
        self.regs_out();
        self.b.ins().store(self.mf, target, self.ctx, 44);
        let fp = self.b.ins().load(I64, self.mf, self.ctx, 48);
        self.b.ins().call_indirect(self.callee, fp, &[self.ctx]);
        self.regs_in();
    }
    fn cond(&mut self, m: &str) -> Result<Value, Unsupported> {
        let a = self.b.use_var(self.fa);
        let b = self.b.use_var(self.fb);
        let cc = match m {
            "je" | "jz" => IntCC::Equal,
            "jne" | "jnz" => IntCC::NotEqual,
            "jb" | "jc" | "jnae" => IntCC::UnsignedLessThan,
            "jae" | "jnb" | "jnc" => IntCC::UnsignedGreaterThanOrEqual,
            "jbe" | "jna" => IntCC::UnsignedLessThanOrEqual,
            "ja" | "jnbe" => IntCC::UnsignedGreaterThan,
            "jl" | "jnge" => IntCC::SignedLessThan,
            "jge" | "jnl" => IntCC::SignedGreaterThanOrEqual,
            "jle" | "jng" => IntCC::SignedLessThanOrEqual,
            "jg" | "jnle" => IntCC::SignedGreaterThan,
            "js" | "jns" => {
                let d = self.b.ins().isub(a, b);
                let z = self.b.ins().iconst(I32, 0);
                return Ok(self.b.ins().icmp(if m == "js" { IntCC::SignedLessThan } else { IntCC::SignedGreaterThanOrEqual }, d, z));
            }
            _ => return Err(Unsupported),
        };
        Ok(self.b.ins().icmp(cc, a, b))
    }
    fn exit(&mut self) {
        self.regs_out();
        self.b.ins().return_(&[]);
    }

    /// one instruction; Ok(true) when it ended the block (jump, return)
    fn insn(&mut self, i: &Ins, next: Option<u32>) -> Result<bool, Unsupported> {
        let o = &i.ops;
        let m = i.mnemonic.as_str();
        match m {
            "mov" => {
                let v = self.read(&o[1])?;
                self.write(&o[0], v)?;
            }
            "movzx" => {
                let v = self.read(&o[1])?;
                self.write(&o[0], v)?;
            }
            "movsx" => {
                let bits = crate::lift::op_bits(&o[1]);
                let v = self.read(&o[1])?;
                let n = self.b.ins().ireduce(Self::ty(bits), v);
                let s = self.b.ins().sextend(I32, n);
                self.write(&o[0], s)?;
            }
            "lea" => {
                let a = self.addr(&o[1])?;
                self.write(&o[0], a)?;
            }
            "add" | "sub" | "and" | "or" | "xor" | "cmp" | "test" | "adc" | "sbb" => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                let r = match m {
                    "add" | "adc" => self.b.ins().iadd(a, b),
                    "sub" | "cmp" | "sbb" => self.b.ins().isub(a, b),
                    "and" | "test" => self.b.ins().band(a, b),
                    "or" => self.b.ins().bor(a, b),
                    _ => self.b.ins().bxor(a, b),
                };
                self.flags(a, b, 1);
                if m != "cmp" && m != "test" {
                    self.write(&o[0], r)?;
                }
            }
            "inc" | "dec" | "neg" | "not" => {
                let a = self.read(&o[0])?;
                let r = match m {
                    "inc" => self.b.ins().iadd_imm(a, 1),
                    "dec" => self.b.ins().iadd_imm(a, -1),
                    "neg" => self.b.ins().ineg(a),
                    _ => self.b.ins().bnot(a),
                };
                if m != "not" {
                    let z = self.b.ins().iconst(I32, 0);
                    self.flags(r, z, 2);
                }
                self.write(&o[0], r)?;
            }
            "shl" | "sal" | "shr" | "sar" | "rol" | "ror" => {
                let a = self.read(&o[0])?;
                let c = if o.len() > 1 { self.read(&o[1])? } else { self.b.ins().iconst(I32, 1) };
                let c = self.b.ins().band_imm(c, 31);
                let r = match m {
                    "shl" | "sal" => self.b.ins().ishl(a, c),
                    "shr" => self.b.ins().ushr(a, c),
                    "sar" => self.b.ins().sshr(a, c),
                    "rol" => self.b.ins().rotl(a, c),
                    _ => self.b.ins().rotr(a, c),
                };
                let z = self.b.ins().iconst(I32, 0);
                self.flags(r, z, 3);
                self.write(&o[0], r)?;
            }
            "imul" if o.len() >= 2 => {
                let a = if o.len() == 3 { self.read(&o[1])? } else { self.read(&o[0])? };
                let b = if o.len() == 3 { self.read(&o[2])? } else { self.read(&o[1])? };
                let r = self.b.ins().imul(a, b);
                self.write(&o[0], r)?;
            }
            "push" => {
                let v = self.read(&o[0])?;
                self.push(v);
            }
            "pop" => {
                let v = self.pop();
                self.write(&o[0], v)?;
            }
            "nop" | "int3" => {}
            "cdq" => {
                let a = self.get(0);
                let s = self.b.ins().sshr_imm(a, 31);
                self.set(2, s);
            }
            "xchg" => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                self.write(&o[0], b)?;
                self.write(&o[1], a)?;
            }
            "leave" => {
                let bp = self.get(5);
                self.set(4, bp);
                let v = self.pop();
                self.set(5, v);
            }
            "call" => {
                let ret = self.b.ins().iconst(I32, (i.address + i.size) as i64);
                self.push(ret);
                let t = self.read(&o[0])?;
                self.call(t);
            }
            "ret" => {
                let _ = self.pop();
                if let Some(x) = o.first() {
                    let sp = self.get(4);
                    let sp = self.b.ins().iadd_imm(sp, x.imm);
                    self.set(4, sp);
                }
                self.exit();
                return Ok(true);
            }
            "jmp" => {
                match i.branch_target().and_then(|t| self.blocks.get(&t).copied()) {
                    Some(bl) => {
                        self.b.ins().jump(bl, &[]);
                    }
                    None => {
                        let t = self.read(&o[0])?;
                        self.call(t);
                        self.exit();
                    }
                }
                return Ok(true);
            }
            _ if m.starts_with('j') && m != "jmp" && m != "jecxz" && m != "jcxz" => {
                let c = self.cond(m)?;
                let t = i.branch_target().ok_or(Unsupported)?;
                let fall = next.and_then(|n| self.blocks.get(&n).copied());
                let (tb, fb) = match (self.blocks.get(&t).copied(), fall) {
                    (Some(tb), Some(fb)) => (tb, fb),
                    _ => return Err(Unsupported),
                };
                self.b.ins().brif(c, tb, &[], fb, &[]);
                return Ok(true);
            }
            _ => return Err(Unsupported),
        }
        Ok(false)
    }
}

fn translate(f: &LFunc, func: &mut ir::Function, fbc: &mut FunctionBuilderContext, cfg: cranelift_codegen::isa::TargetFrontendConfig) -> Result<usize, Unsupported> {
    let mut b = FunctionBuilder::new(func, fbc);
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I64));
    let callee = b.import_signature(sig);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    let mut blocks: FxMap<u32, Block> = FxMap::default();
    for bl in &f.blocks {
        blocks.insert(bl.start, b.create_block());
    }
    b.switch_to_block(entry);
    let ctx = b.block_params(entry)[0];
    let regs = [0; 8].map(|_| b.declare_var(I32));
    let (fa, fb, fk) = (b.declare_var(I32), b.declare_var(I32), b.declare_var(I32));
    let mf = MemFlagsData::trusted();
    let base = b.ins().load(I64, mf, ctx, 56);
    let mut t = Tr { b, regs, fa, fb, fk, ctx, base, blocks: &blocks, callee, mf };
    t.regs_in();
    let first = *blocks.get(&f.address).ok_or(Unsupported)?;
    t.b.ins().jump(first, &[]);
    let mut n = 0;
    for (k, bl) in f.blocks.iter().enumerate() {
        let me = blocks[&bl.start];
        t.b.switch_to_block(me);
        let mut ended = false;
        for (j, ins) in bl.instructions.iter().enumerate() {
            let next = bl.instructions.get(j + 1).map(|x| x.address).or_else(|| f.blocks.get(k + 1).map(|x| x.start));
            ended = t.insn(ins, next)?;
            n += 1;
            if ended {
                break;
            }
        }
        if !ended {
            match f.blocks.get(k + 1) {
                Some(nb) => {
                    let nb = blocks[&nb.start];
                    t.b.ins().jump(nb, &[]);
                }
                None => t.exit(),
            }
        }
    }
    t.b.seal_all_blocks();
    t.b.finalize(cfg);
    Ok(n)
}

/// fo2recomp clif-bench <exe> <catalog.json> [opt_level] [regalloc]: translate and compile every catalogue
/// function the spike covers, for aarch64; prints coverage, time and code size.
pub fn bench(exe: &str, catalog: &str, opt: &str, regalloc: &str) {
    let pe = Pe::load(exe);
    let img = pe.mapped_image();
    let cat = Catalog::read(catalog);
    let mut flags = settings::builder();
    flags.set("opt_level", opt).unwrap();
    flags.set("regalloc_algorithm", regalloc).unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-unknown-linux-gnu")
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut md = Decoder::new(true);
    let mut fbc = FunctionBuilderContext::new();
    let mut cctx = Context::new();
    let (mut ok, mut skipped, mut insns, mut skipped_insns, mut code) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut t_tr, mut t_cc) = (0f64, 0f64);
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I64));
    for (k, fd) in cat.funcs.iter().enumerate() {
        let f = crate::liftcmd::rebuild(&mut md, &img, pe.image_base, &cat, fd);
        let total: usize = f.blocks.iter().map(|b| b.instructions.len()).sum();
        cctx.clear();
        cctx.func = ir::Function::with_name_signature(UserFuncName::user(0, k as u32), sig.clone());
        let t0 = Instant::now();
        let r = translate(&f, &mut cctx.func, &mut fbc, isa.frontend_config());
        t_tr += t0.elapsed().as_secs_f64();
        match r {
            Err(_) => {
                // the builder was left half-way: start the next function with a fresh one
                fbc = FunctionBuilderContext::new();
                skipped += 1;
                skipped_insns += total;
                continue;
            }
            Ok(n) => {
                let t1 = Instant::now();
                match cctx.compile(&*isa, &mut ControlPlane::default()) {
                    Ok(c) => {
                        code += c.code_buffer().len();
                        ok += 1;
                        insns += n;
                    }
                    Err(e) => {
                        eprintln!("sub_{:08X}: {:?}", fd.address, e.inner);
                        skipped += 1;
                    }
                }
                t_cc += t1.elapsed().as_secs_f64();
            }
        }
    }
    println!(
        "opt {opt}, regalloc {regalloc}: {ok} functions compiled ({insns} x86 instructions), {skipped} skipped ({skipped_insns} instructions); \
         translate {t_tr:.2} s, compile {t_cc:.2} s = {:.1} us per instruction; aarch64 code {:.1} MB",
        1e6 * t_cc / insns.max(1) as f64,
        code as f64 / 1e6
    );
}

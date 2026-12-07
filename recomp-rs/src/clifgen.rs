//! The Cranelift backend (`fo2recomp lift --clif`, feature "clif"): a catalogue function whose instructions are all
//! in the integer subset below is compiled straight to aarch64 instead of going through C and clang. It computes
//! exactly what lift.rs writes for the same instruction -- the same lazy flag tuple (_flag_k/_flag_a/_flag_b/_cf),
//! the same static condition shortcuts (with their quirks: `cmp; jo` is never taken), the same partial-register
//! and stack macros, RECOMP_CALL / RECOMP_ICALL / RECOMP_ITAIL as arm64_guest.h defines them for a function out of
//! the local x87 window scheme -- so the two backends can be mixed function by function in one binary.
//!
//! Each function becomes `clif_sub_XXXXXXXX(RecompCpu *cpu)` in an ELF object; a one-line C thunk `sub_XXXXXXXX`
//! (clif_thunks.c) passes it &g_cpu. Calls go through the C names, so the dispatch table, overrides, merged groups
//! and the clang-compiled functions see no difference. Anything outside the subset (x87, SSE, MMX, string ops,
//! rotates, bit tests, flags words, hooks, setjmp...) leaves the whole function to clang.

use crate::cs::{Op, OP_IMM, OP_MEM, OP_REG};
use crate::fx::{FxMap, FxSet};
use crate::lift::{op_bits, reg16, reg32, reg8h, reg8l, Ins, LFunc};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{types, AbiParam, Block, InstBuilder, MemFlagsData, Signature, UserFuncName, Value};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{ir, Context};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use std::collections::BTreeMap;

const I8: ir::Type = types::I8;
const I16: ir::Type = types::I16;
const I32: ir::Type = types::I32;
const I64: ir::Type = types::I64;
const F32: ir::Type = types::F32;
const F64: ir::Type = types::F64;

/// RecompCpu (recomp_types.h, RECOMP_TLS_STRUCT): byte offsets. clif_rt.c checks them with _Static_assert.
const OFF_REG: [i32; 8] = [0, 4, 8, 12, 16, 20, 24, 28]; // eax ecx edx ebx esp esi edi ebp
const OFF_FK: i32 = 32;
const OFF_FA: i32 = 36;
const OFF_FB: i32 = 40;
const OFF_CF: i32 = 44;
const OFF_FS: i32 = 52;
const OFF_GS: i32 = 56;
const OFF_ICALL_VA: i32 = 60;
const OFF_FP_TOP: i32 = 64;
const OFF_FP_SP: i32 = 68;
const OFF_FPU_CW: i32 = 72;
const OFF_ST_WIN: i32 = 152;
const OFF_ST_I64: i32 = 2200;
const NFS_LWB: i32 = 16;
const RECOMP_X87_SLOTS: i64 = 256;
/// RecompCpu.clif_backedges (appended for this backend)
const OFF_BACKEDGES: i32 = 4248;
const GUEST_BASE: i64 = 0x10_0000_0000; // NFS_FIXED_GUEST_BASE
const RETADDR: i64 = 0xDEAD_0000; // RECOMP_RETADDR
const YIELD_EVERY: i64 = 0x10000; // RECOMP_YIELD_EVERY

const EAX: usize = 0;
const ECX: usize = 1;
const EDX: usize = 2;
const ESP: usize = 4;
const EBP: usize = 7;

fn reg_index(name: &str) -> usize {
    ["eax", "ecx", "edx", "ebx", "esp", "esi", "edi", "ebp"].iter().position(|&n| n == name).unwrap()
}

// FK_* (recomp_types.h)
const FK_CMP: i64 = 1;
const FK_ADD: i64 = 2;
const FK_TEST: i64 = 3;
const FK_EFLAGS: i64 = 8;
const FK_INC: i64 = 6;
const FK_DEC: i64 = 7;

fn flag_kind(setter: &str) -> i64 {
    match setter {
        "cmp" | "sub" => FK_CMP,
        "dec" => FK_DEC,
        "add" => FK_ADD,
        "inc" => FK_INC,
        "and" | "or" | "xor" | "test" => FK_TEST,
        "bt" | "bts" | "btr" | "btc" => 4,
        "fcom" => 5,
        "eflags" => FK_EFLAGS,
        _ => FK_CMP,
    }
}

// CC_* (recomp_types.h)
fn cond_code(j: &str) -> Option<i64> {
    Some(match j {
        "je" | "jz" => 0,
        "jne" | "jnz" => 1,
        "js" => 2,
        "jns" => 3,
        "jg" | "jnle" => 4,
        "jge" | "jnl" => 5,
        "jl" | "jnge" => 6,
        "jle" | "jng" => 7,
        "ja" | "jnbe" => 8,
        "jae" | "jnb" | "jnc" => 9,
        "jb" | "jnae" | "jc" => 10,
        "jbe" | "jna" => 11,
        "jo" => 12,
        "jno" => 13,
        "jp" | "jpe" => 14,
        "jnp" | "jpo" => 15,
        _ => return None,
    })
}

/// lift.rs cond_entry: the static macro names (CMP_x, TEST_x) per jcc form
fn cond_entry(j: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match j {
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

#[derive(Debug)]
pub struct Unsupported;
type R<T> = Result<T, Unsupported>;

/// What the module needs from the lift around one function.
pub struct Env<'a> {
    pub iat: &'a BTreeMap<u32, (String, String)>,
    pub lifted: &'a FxSet<u32>,
    pub hook_sites: &'a FxSet<u32>,
    /// direct calls lift.rs rewrites (setjmp/longjmp): their callers stay in C
    pub rewritten_calls: &'a FxSet<u32>,
}

pub struct Backend {
    module: ObjectModule,
    ctx: Context,
    fbc: FunctionBuilderContext,
    funcs: FxMap<String, FuncId>,
    sig_void: Signature,
    sig_cpu: Signature,
    n_sites: usize,
    pub compiled: Vec<u32>,
    prefix: String,
    tag: String,
}

impl Backend {
    pub fn new(prefix: &str) -> Backend {
        Self::named(prefix, "clif")
    }

    /// `tag`: the object's name and its rename header's ("clif": the lift's integer stage, "clif2": the x87 stage)
    pub fn named(prefix: &str, tag: &str) -> Backend {
        let mut flags = settings::builder();
        flags.set("opt_level", "speed").unwrap();
        flags.set("is_pic", "false").unwrap();
        let isa: OwnedTargetIsa = cranelift_codegen::isa::lookup_by_name("aarch64-unknown-linux-gnu")
            .unwrap()
            .finish(settings::Flags::new(flags))
            .unwrap();
        let mut ob = ObjectBuilder::new(isa, format!("{prefix}{tag}"), cranelift_module::default_libcall_names()).unwrap();
        // One section per function (.text.<name>), as clang's -ffunction-sections: the link can then place the
        // functions a race runs most next to each other (kit/build.sh, the link order file).
        ob.per_function_section(true);
        let module = ObjectModule::new(ob);
        let mut sig_cpu = Signature::new(CallConv::SystemV);
        sig_cpu.params.push(AbiParam::new(I64));
        Backend {
            module,
            ctx: Context::new(),
            fbc: FunctionBuilderContext::new(),
            funcs: FxMap::default(),
            sig_void: Signature::new(CallConv::SystemV),
            sig_cpu,
            n_sites: 0,
            compiled: Vec::new(),
            prefix: prefix.to_string(),
            tag: tag.to_string(),
        }
    }

    fn import(&mut self, name: &str, sig: &Signature) -> FuncId {
        if let Some(&id) = self.funcs.get(name) {
            return id;
        }
        let id = self.module.declare_function(name, Linkage::Import, sig).unwrap();
        self.funcs.insert(name.to_string(), id);
        id
    }

    /// Try one function. Ok(true): compiled into the object (its thunk is owed); Ok(false): left to clang.
    pub fn try_function(&mut self, f: &LFunc, env: &Env) -> bool {
        self.try_group(f, env, &[])
    }

    /// A merged group's body (lift.rs lift_group: `extra` are the other members' entries; their C wrappers stay)
    pub fn try_group(&mut self, f: &LFunc, env: &Env, extra: &[u32]) -> bool {
        // a pre-pass over the instructions: anything outside the subset, a hook site or a rewritten call
        for b in &f.blocks {
            for i in &b.instructions {
                if env.hook_sites.contains(&i.address) || !supported(i) {
                    return false;
                }
                if i.mnemonic == "call" {
                    if let Some(t) = i.branch_target() {
                        if env.rewritten_calls.contains(&t) {
                            return false;
                        }
                    }
                }
            }
        }
        if f.blocks.is_empty() {
            return false;
        }
        self.ctx.clear();
        self.ctx.func = ir::Function::with_name_signature(UserFuncName::user(0, f.address), self.sig_cpu.clone());
        let r = {
            let mut tr = Tr::new(self, f, env);
            let r = tr.function(f, extra);
            if r.is_ok() {
                tr.b.seal_all_blocks();
                tr.b.finalize(tr.cfg);
            }
            r
        };
        if r.is_err() {
            self.fbc = FunctionBuilderContext::new();
            return false;
        }
        let name = format!("clif_sub_{:08X}", f.address);
        let id = self.module.declare_function(&name, Linkage::Export, &self.sig_cpu).unwrap();
        match self.module.define_function(id, &mut self.ctx) {
            Ok(()) => {
                self.compiled.push(f.address);
                true
            }
            Err(e) => {
                eprintln!("[clif] sub_{:08X}: {e:?}", f.address);
                false
            }
        }
    }

    /// The object and the functions in it (the caller writes thunks for several objects at once: thunks_text)
    pub fn finish_parts(self) -> (Vec<u8>, Vec<u32>) {
        (self.module.finish().emit().unwrap(), self.compiled)
    }

    /// The object, and the thunks that give each compiled function its C name.
    pub fn finish(self, outdir: &str) -> (Vec<u8>, String) {
        let mut th = String::from(
            "/* AUTO-GENERATED by fo2recomp lift --clif. DO NOT EDIT, DO NOT COMMIT. */\n#include \"recomp_types.h\"\n",
        );
        // FO2_CLIF_DUAL (diagnostic builds, build.sh FO2_CLIF_DUAL=1): the clang version of each function is linked
        // too, as c_sub_X (clif_rename.h), and FO2_CLIF picks one per function at run time (clif_rt.c clif_rt_on)
        th += "#ifdef FO2_CLIF_DUAL\nint clif_rt_on(uint32_t va);\n#define CLIF_CALL(a, f, c) do { if (clif_rt_on(a)) f(&g_cpu); else c(); } while (0)\n#else\n#define CLIF_CALL(a, f, c) f(&g_cpu)\n#endif\n";
        let mut ren = String::from("/* AUTO-GENERATED by fo2recomp lift --clif: the clang copies of the Cranelift-compiled functions (FO2_CLIF_DUAL) */\n");
        for a in &self.compiled {
            th += &format!("void clif_sub_{a:08X}(RecompCpu *); void c_sub_{a:08X}(void); void sub_{a:08X}(void) {{ CLIF_CALL(0x{a:08X}u, clif_sub_{a:08X}, c_sub_{a:08X}); }}\n");
            ren += &format!("#define sub_{a:08X} c_sub_{a:08X}\n");
        }
        std::fs::write(std::path::Path::new(outdir).join(format!("{}{}_rename.h", self.prefix, self.tag)), ren).unwrap();
        (self.module.finish().emit().unwrap(), th)
    }
}

/// The thunks (and the FO2_CLIF_DUAL rename header) for functions compiled into Cranelift objects
pub fn thunks_text(addrs: &[u32]) -> (String, String) {
    let mut th = String::from("/* AUTO-GENERATED by fo2recomp lift --clif. DO NOT EDIT, DO NOT COMMIT. */
#include \"recomp_types.h\"
");
    th += "#ifdef FO2_CLIF_DUAL
int clif_rt_on(uint32_t va);
#define CLIF_CALL(a, f, c) do { if (clif_rt_on(a)) f(&g_cpu); else c(); } while (0)
#else
#define CLIF_CALL(a, f, c) f(&g_cpu)
#endif
";
    let mut ren = String::from("/* AUTO-GENERATED by fo2recomp lift --clif: the clang copies of the Cranelift-compiled functions (FO2_CLIF_DUAL) */
");
    for a in addrs {
        th += &format!("void clif_sub_{a:08X}(RecompCpu *); void c_sub_{a:08X}(void); void sub_{a:08X}(void) {{ CLIF_CALL(0x{a:08X}u, clif_sub_{a:08X}, c_sub_{a:08X}); }}
");
        ren += &format!("#define sub_{a:08X} c_sub_{a:08X}
");
    }
    (th, ren)
}

/// lift.rs lift_rest's string operations: (kind, element size, rep, rep stop) with kind "movs" "stos" "lods" "cmps"
/// "scas"; the opcode guard keeps SSE movsd out, as lift.rs does
fn string_op(i: &Ins) -> Option<(&'static str, u32, bool, Option<&'static str>)> {
    let m = i.mnemonic.as_str();
    let last = m.split_whitespace().last().unwrap_or("");
    let op = i.bytes.iter().copied().find(|b| !matches!(b, 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0x66 | 0x67 | 0xF0 | 0xF2 | 0xF3)).unwrap_or(0);
    if matches!(last, "movsb" | "movsd" | "movsw" | "stosb" | "stosw" | "stosd" | "lodsb" | "lodsw" | "lodsd") && !i.bytes.is_empty() && matches!(op, 0xA4 | 0xA5 | 0xAA | 0xAB | 0xAC | 0xAD) {
        let rep = m.contains(' ') || i.bytes.iter().take(4).any(|&b| b == 0xF2 || b == 0xF3);
        let esz = match last.as_bytes()[4] {
            b'b' => 1,
            b'w' => 2,
            _ => 4,
        };
        let kind = if last.starts_with("movs") { "movs" } else if last.starts_with("stos") { "stos" } else { "lods" };
        return Some((kind, esz, rep, None));
    }
    // lift.rs string_cmp_base: cmps/scas with the A6/A7/AE/AF opcode
    if matches!(last, "cmpsb" | "cmpsw" | "cmpsd" | "scasb" | "scasw" | "scasd") && matches!(op, 0xA6 | 0xA7 | 0xAE | 0xAF) {
        let parts: Vec<&str> = m.split_whitespace().collect();
        let repw = if parts.len() > 1 { parts[0] } else { "" };
        let size = match last.as_bytes()[last.len() - 1] {
            b'b' => 1,
            b'w' => 2,
            _ => 4,
        };
        let stop = match repw {
            "rep" | "repe" | "repz" => Some("ne"),
            "repne" | "repnz" => Some("eq"),
            _ => None,
        };
        let kind = if last.starts_with("cmps") { "cmps" } else { "scas" };
        // a lone `rep` prefix word that is not one of these leaves lift.rs's non-rep form
        return Some((kind, size, stop.is_some(), stop));
    }
    None
}

/// The instructions this backend covers (everything else: the function stays in C).
fn supported(i: &Ins) -> bool {
    let m = i.mnemonic.as_str();
    if i.ops.iter().any(|o| o.kind == OP_REG && reg32(o.reg).is_none() && reg16(o.reg).is_none() && reg8l(o.reg).is_none() && reg8h(o.reg).is_none()) {
        return false; // segment, x87, MMX, SSE registers
    }
    if i.ops.iter().any(|o| o.kind == OP_MEM && (o.size == 8 || o.size > 4 || (o.base != 0 && reg32(o.base).is_none()) || (o.index != 0 && reg32(o.index).is_none()))) {
        return false;
    }
    if string_op(i).is_some() {
        return true;
    }
    if m.starts_with("lock") || m.starts_with("rep") {
        return false;
    }
    if matches!(m, "loop" | "loope" | "loopne" | "jecxz" | "jcxz") {
        return i.ops.first().map_or(false, |o| o.kind == OP_IMM);
    }
    let is_j = (m.starts_with('j') && m != "jmp" && m != "jecxz" && m != "jcxz" && cond_code(m).is_some() && cond_entry(m).is_some()) || m == "jmp";
    let is_set = m.starts_with("set") && cond_entry(&format!("j{}", &m[3..])).is_some();
    let is_cmov = m.starts_with("cmov") && cond_entry(&format!("j{}", &m[4..])).is_some();
    if is_j || is_set || is_cmov {
        return true;
    }
    match m {
        "mov" | "movzx" | "movsx" | "lea" | "xchg" | "bswap" | "push" | "pop" | "add" | "sub" | "inc" | "dec" | "neg"
        | "not" | "and" | "or" | "xor" | "shl" | "sal" | "shr" | "sar" | "cmp" | "test" | "adc" | "sbb" | "call"
        | "ret" | "cdq" | "cwde" | "cwd" | "cbw" | "cld" | "std" | "clc" | "stc" | "leave" | "int3" => true,
        "imul" => true,
        "mul" | "div" | "idiv" => i.ops.len() == 1,
        _ => m == "nop" || m.starts_with("nop"),
    }
}

struct Tr<'a, 'e> {
    b: FunctionBuilder<'a>,
    cfg: cranelift_codegen::isa::TargetFrontendConfig,
    env: &'e Env<'e>,
    module: &'a mut ObjectModule,
    funcs: &'a mut FxMap<String, FuncId>,
    n_sites: &'a mut usize,
    prefix: String,
    tag: String,
    sig_void: ir::SigRef,
    regs: [Variable; 8],
    fa: Variable,
    fb: Variable,
    fk: Variable,
    cf: Variable,
    df: Variable,
    cpu: Value,
    mf: MemFlagsData,
    blocks: FxMap<u32, Block>,
    labels: FxSet<u32>,
    jump_targets: Vec<u32>,
    // lift.rs Lifter state
    flag_state: Option<&'static str>,
    /// x87 functions in the local window scheme (Backend::try_x87): the window's state, None otherwise
    x: Option<X87>,
    /// the instruction being translated (its call's x87 depth change is looked up by address)
    cur_addr: u32,
    flag_width: Option<u32>,
    insn_flag_width: u32,
    captured: bool,
    ended: bool,
}

impl<'a, 'e> Tr<'a, 'e> {
    fn new(be: &'a mut Backend, f: &LFunc, env: &'e Env<'e>) -> Self {
        let cfg = be.module.isa().frontend_config();
        let mut b = FunctionBuilder::new(&mut be.ctx.func, &mut be.fbc);
        let sig_void = b.import_signature(be.sig_void.clone());
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let cpu = b.block_params(entry)[0];
        let regs = [0; 8].map(|_| b.declare_var(I32));
        let (fa, fb, fk, cf) = (b.declare_var(I32), b.declare_var(I32), b.declare_var(I32), b.declare_var(I32));
        let df = b.declare_var(I32);
        let mut blocks = FxMap::default();
        for bl in &f.blocks {
            blocks.insert(bl.start, b.create_block());
        }
        Tr {
            b,
            cfg,
            env,
            module: &mut be.module,
            funcs: &mut be.funcs,
            n_sites: &mut be.n_sites,
            prefix: be.prefix.clone(),
            tag: be.tag.clone(),
            sig_void,
            regs,
            fa,
            fb,
            fk,
            cf,
            df,
            cpu,
            mf: MemFlagsData::new().with_notrap(),
            labels: f.blocks.iter().map(|b| b.start).collect(),
            jump_targets: f.jump_targets.clone(),
            blocks,
            flag_state: None,
            flag_width: None,
            insn_flag_width: 32,
            captured: false,
            ended: false,
            x: None,
            cur_addr: 0,
        }
    }

    // ---- small helpers
    fn c32(&mut self, v: i64) -> Value {
        self.b.ins().iconst(I32, v & 0xFFFF_FFFF)
    }
    fn get(&mut self, r: usize) -> Value {
        self.b.use_var(self.regs[r])
    }
    fn set(&mut self, r: usize, v: Value) {
        self.b.def_var(self.regs[r], v)
    }
    fn var(&mut self, v: Variable) -> Value {
        self.b.use_var(v)
    }
    fn def(&mut self, v: Variable, x: Value) {
        self.b.def_var(v, x)
    }
    fn bool32(&mut self, c: Value) -> Value {
        self.b.ins().uextend(I32, c)
    }
    fn cpu_load(&mut self, off: i32) -> Value {
        self.b.ins().load(I32, self.mf, self.cpu, off)
    }
    fn cpu_store(&mut self, v: Value, off: i32) {
        self.b.ins().store(self.mf, v, self.cpu, off);
    }
    fn host(&mut self, a: Value) -> Value {
        let w = self.b.ins().uextend(I64, a);
        self.b.ins().iadd_imm(w, GUEST_BASE)
    }
    fn mem_load(&mut self, a: Value, size: u32) -> Value {
        let h = self.host(a);
        let t = match size {
            1 => I8,
            2 => I16,
            _ => I32,
        };
        let v = self.b.ins().load(t, self.mf, h, 0);
        if t == I32 {
            v
        } else {
            self.b.ins().uextend(I32, v)
        }
    }
    fn mem_store(&mut self, a: Value, size: u32, v: Value) {
        let h = self.host(a);
        let v = match size {
            1 => self.b.ins().ireduce(I8, v),
            2 => self.b.ins().ireduce(I16, v),
            _ => v,
        };
        self.b.ins().store(self.mf, v, h, 0);
    }
    fn func_ref(&mut self, name: &str, sig: Signature) -> ir::FuncRef {
        let id = match self.funcs.get(name) {
            Some(&id) => id,
            None => {
                let id = self.module.declare_function(name, Linkage::Import, &sig).unwrap();
                self.funcs.insert(name.to_string(), id);
                id
            }
        };
        self.module.declare_func_in_func(id, self.b.func)
    }
    fn sig(params: &[ir::Type], ret: &[ir::Type]) -> Signature {
        let mut s = Signature::new(CallConv::SystemV);
        for &p in params {
            s.params.push(AbiParam::new(p));
        }
        for &r in ret {
            s.returns.push(AbiParam::new(r));
        }
        s
    }
    fn call_helper(&mut self, name: &str, params: &[ir::Type], ret: &[ir::Type], args: &[Value]) -> Option<Value> {
        let f = self.func_ref(name, Self::sig(params, ret));
        let c = self.b.ins().call(f, args);
        self.b.inst_results(c).first().copied()
    }

    // ---- operands (lift.rs fmt_read / fmt_write / fmt_mem_addr)
    fn addr(&mut self, o: &Op) -> R<Value> {
        let mut a: Option<Value> = None;
        if o.base != 0 {
            a = Some(self.get(reg_index(reg32(o.base).ok_or(Unsupported)?)));
        }
        if o.index != 0 {
            let mut v = self.get(reg_index(reg32(o.index).ok_or(Unsupported)?));
            if o.scale > 1 {
                v = self.b.ins().imul_imm(v, o.scale as i64);
            }
            a = Some(match a {
                Some(x) => self.b.ins().iadd(x, v),
                None => v,
            });
        }
        let mut a = match a {
            Some(x) if o.disp != 0 => self.b.ins().iadd_imm(x, o.disp),
            Some(x) => x,
            None => self.c32(o.disp),
        };
        if o.segment == crate::lift::R_FS || o.segment == crate::lift::R_GS {
            let s = self.cpu_load(if o.segment == crate::lift::R_FS { OFF_FS } else { OFF_GS });
            a = self.b.ins().iadd(s, a);
        }
        Ok(a)
    }
    fn read(&mut self, o: &Op) -> R<Value> {
        match o.kind {
            OP_IMM => Ok(self.c32(o.imm)),
            OP_REG => {
                if let Some(n) = reg32(o.reg) {
                    Ok(self.get(reg_index(n)))
                } else if let Some(n) = reg16(o.reg) {
                    let v = self.get(reg_index(n));
                    Ok(self.b.ins().band_imm(v, 0xFFFF))
                } else if let Some(n) = reg8l(o.reg) {
                    let v = self.get(reg_index(n));
                    Ok(self.b.ins().band_imm(v, 0xFF))
                } else if let Some(n) = reg8h(o.reg) {
                    let v = self.get(reg_index(n));
                    let s = self.b.ins().ushr_imm(v, 8);
                    Ok(self.b.ins().band_imm(s, 0xFF))
                } else {
                    Err(Unsupported)
                }
            }
            OP_MEM => {
                let a = self.addr(o)?;
                Ok(self.mem_load(a, o.size as u32))
            }
            _ => Err(Unsupported),
        }
    }
    fn write(&mut self, o: &Op, v: Value) -> R<()> {
        match o.kind {
            OP_REG => {
                if let Some(n) = reg32(o.reg) {
                    self.set(reg_index(n), v);
                    return Ok(());
                }
                let (n, keep, mask, sh): (&str, i64, i64, i64) = if let Some(n) = reg16(o.reg) {
                    (n, 0xFFFF_0000, 0xFFFF, 0)
                } else if let Some(n) = reg8l(o.reg) {
                    (n, 0xFFFF_FF00, 0xFF, 0)
                } else if let Some(n) = reg8h(o.reg) {
                    (n, 0xFFFF_00FF, 0xFF, 8)
                } else {
                    return Err(Unsupported);
                };
                let i = reg_index(n);
                let old = self.get(i);
                let k = self.b.ins().band_imm(old, keep);
                let mut nv = self.b.ins().band_imm(v, mask);
                if sh > 0 {
                    nv = self.b.ins().ishl_imm(nv, sh);
                }
                let r = self.b.ins().bor(k, nv);
                self.set(i, r);
                Ok(())
            }
            OP_MEM => {
                let a = self.addr(o)?;
                self.mem_store(a, o.size as u32, v);
                Ok(())
            }
            _ => Err(Unsupported),
        }
    }

    /// lift.rs flag_capture
    fn capture(&mut self, a: Value, b: Value, width: u32) {
        self.captured = true;
        self.flag_width = Some(width);
        self.insn_flag_width = width;
        let (a, b) = if width >= 32 {
            (a, b)
        } else {
            let sh = (32 - width) as i64;
            (self.b.ins().ishl_imm(a, sh), self.b.ins().ishl_imm(b, sh))
        };
        self.def(self.fa, a);
        self.def(self.fb, b);
    }

    fn parity8(&mut self, v: Value) -> Value {
        // recomp_parity8: 1 when the low byte has an even number of bits set
        let lo = self.b.ins().band_imm(v, 0xFF);
        let p = self.b.ins().popcnt(lo);
        let p = self.b.ins().band_imm(p, 1);
        self.b.ins().bxor_imm(p, 1)
    }

    /// recomp_flags_pack(r, cf, af, of)
    fn flags_pack(&mut self, r: Value, cf: Value, af: Value, of: Value) -> Value {
        let mut e = self.b.ins().band_imm(cf, 1);
        e = self.b.ins().bor_imm(e, 0x202);
        let af1 = self.b.ins().band_imm(af, 1);
        let af1 = self.b.ins().ishl_imm(af1, 4);
        e = self.b.ins().bor(e, af1);
        let of1 = self.b.ins().band_imm(of, 1);
        let of1 = self.b.ins().ishl_imm(of1, 11);
        e = self.b.ins().bor(e, of1);
        let z = self.b.ins().icmp_imm(IntCC::Equal, r, 0);
        let z = self.bool32(z);
        let z = self.b.ins().ishl_imm(z, 6);
        e = self.b.ins().bor(e, z);
        let s = self.b.ins().ushr_imm(r, 31);
        let s = self.b.ins().ishl_imm(s, 7);
        e = self.b.ins().bor(e, s);
        let p = self.parity8(r);
        let p = self.b.ins().ishl_imm(p, 2);
        self.b.ins().bor(e, p)
    }

    /// recomp_cond(kind, a, b, cc) for a kind known here (ADD/INC: the only ones lift.rs evaluates that way)
    fn cond_add(&mut self, a: Value, b: Value, cc: i64, sh: i64) -> Value {
        let r = self.b.ins().iadd(a, b);
        let ins = |t: &mut Self, cc: IntCC, x: Value, y: Value| {
            let c = t.b.ins().icmp(cc, x, y);
            t.bool32(c)
        };
        let z0 = self.c32(0);
        let zf = ins(self, IntCC::Equal, r, z0);
        let sf = self.b.ins().ushr_imm(r, 31);
        let cf = ins(self, IntCC::UnsignedLessThan, r, a);
        let axb = self.b.ins().bxor(a, b);
        let naxb = self.b.ins().bnot(axb);
        let axr = self.b.ins().bxor(a, r);
        let o = self.b.ins().band(naxb, axr);
        let of = self.b.ins().ushr_imm(o, 31);
        let one = self.c32(1);
        let not = |t: &mut Self, x: Value| t.b.ins().bxor(x, one);
        Ok::<Value, Unsupported>(match cc {
            0 => zf,
            1 => not(self, zf),
            2 => sf,
            3 => not(self, sf),
            4 => {
                let eq = ins(self, IntCC::Equal, sf, of);
                let nz = not(self, zf);
                self.b.ins().band(nz, eq)
            }
            5 => ins(self, IntCC::Equal, sf, of),
            6 => ins(self, IntCC::NotEqual, sf, of),
            7 => {
                let ne = ins(self, IntCC::NotEqual, sf, of);
                self.b.ins().bor(zf, ne)
            }
            8 => {
                let x = self.b.ins().bor(cf, zf);
                not(self, x)
            }
            9 => not(self, cf),
            10 => cf,
            11 => self.b.ins().bor(cf, zf),
            12 => of,
            13 => not(self, of),
            14 | 15 => {
                let s = self.b.ins().ushr_imm(r, sh);
                let p = self.parity8(s);
                if cc == 14 {
                    p
                } else {
                    not(self, p)
                }
            }
            _ => self.c32(0),
        })
        .unwrap()
    }

    /// x86 condition `cc` from the six flags (recomp_cond's `decide`)
    fn decide(&mut self, cc: i64, zf: Value, sf: Value, cf: Value, of: Value, pf: Value) -> Value {
        let eq = |t: &mut Self, x: Value, y: Value| {
            let c = t.b.ins().icmp(IntCC::Equal, x, y);
            t.bool32(c)
        };
        let not = |t: &mut Self, x: Value| t.b.ins().bxor_imm(x, 1);
        match cc {
            0 => zf,
            1 => not(self, zf),
            2 => sf,
            3 => not(self, sf),
            4 => {
                let e = eq(self, sf, of);
                let nz = not(self, zf);
                self.b.ins().band(nz, e)
            }
            5 => eq(self, sf, of),
            6 => {
                let e = eq(self, sf, of);
                not(self, e)
            }
            7 => {
                let e = eq(self, sf, of);
                let ne = not(self, e);
                self.b.ins().bor(zf, ne)
            }
            8 => {
                let x = self.b.ins().bor(cf, zf);
                not(self, x)
            }
            9 => not(self, cf),
            10 => cf,
            11 => self.b.ins().bor(cf, zf),
            12 => of,
            13 => not(self, of),
            14 => pf,
            _ => not(self, pf),
        }
    }

    /// recomp_cond_cf(kind, a, b, cc, cf) inline: every kind's answer, picked by the kind (a constant kind folds)
    fn cond_generic(&mut self, k: Value, a: Value, b: Value, cc: i64, cfin: Value) -> Value {
        let kind = self.b.ins().band_imm(k, 0xFF);
        let sh = self.b.ins().ushr_imm(k, 8);
        let z = self.c32(0);
        let bit = |t: &mut Self, v: Value, n: i64| {
            let s = t.b.ins().ushr_imm(v, n);
            t.b.ins().band_imm(s, 1)
        };
        // FK_EFLAGS
        let (ecf, epf, ezf, esf, eof) = (bit(self, a, 0), bit(self, a, 2), bit(self, a, 6), bit(self, a, 7), bit(self, a, 11));
        let r_eflags = self.decide(cc, ezf, esf, ecf, eof, epf);
        // FK_FCOM: a is -1/0/1, 2 = unordered
        let r_fcom = {
            let unord = self.b.ins().icmp_imm(IntCC::Equal, a, 2);
            let u = self.c32(matches!(cc, 0 | 10 | 11 | 14) as i64);
            let o = match cc {
                15 => self.c32(1),
                0 => {
                    let c = self.b.ins().icmp_imm(IntCC::Equal, a, 0);
                    self.bool32(c)
                }
                1 => {
                    let c = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                    self.bool32(c)
                }
                10 | 6 => {
                    let c = self.b.ins().icmp_imm(IntCC::SignedLessThan, a, 0);
                    self.bool32(c)
                }
                11 | 7 => {
                    let c = self.b.ins().icmp_imm(IntCC::SignedLessThanOrEqual, a, 0);
                    self.bool32(c)
                }
                8 | 4 => {
                    let c = self.b.ins().icmp_imm(IntCC::SignedGreaterThan, a, 0);
                    self.bool32(c)
                }
                9 | 5 => {
                    let c = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, a, 0);
                    self.bool32(c)
                }
                _ => z,
            };
            self.b.ins().select(unord, u, o)
        };
        // the arithmetic kinds: result, CF, OF; ZF SF PF from the result
        let arith = |t: &mut Self, r: Value, cf: Value, of: Value| {
            let zf = {
                let c = t.b.ins().icmp_imm(IntCC::Equal, r, 0);
                t.bool32(c)
            };
            let sf = t.b.ins().ushr_imm(r, 31);
            let rs = t.b.ins().ushr(r, sh);
            let pf = t.parity8(rs);
            t.decide(cc, zf, sf, cf, of, pf)
        };
        let r_add = {
            let r = self.b.ins().iadd(a, b);
            let c = self.b.ins().icmp(IntCC::UnsignedLessThan, r, a);
            let cf = self.bool32(c);
            let axb = self.b.ins().bxor(a, b);
            let n = self.b.ins().bnot(axb);
            let axr = self.b.ins().bxor(a, r);
            let o = self.b.ins().band(n, axr);
            let of = self.b.ins().ushr_imm(o, 31);
            arith(self, r, cf, of)
        };
        let r_test = {
            let r = self.b.ins().band(a, b);
            arith(self, r, z, z)
        };
        let r_bt = {
            let s = self.b.ins().band_imm(b, 31);
            let v = self.b.ins().ushr(a, s);
            let cf = self.b.ins().band_imm(v, 1);
            arith(self, z, cf, z)
        };
        let r_sub = {
            let r = self.b.ins().isub(a, b);
            let c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b);
            let cf = self.bool32(c);
            let axb = self.b.ins().bxor(a, b);
            let axr = self.b.ins().bxor(a, r);
            let o = self.b.ins().band(axb, axr);
            let of = self.b.ins().ushr_imm(o, 31);
            arith(self, r, cf, of)
        };
        let pick = |t: &mut Self, kv: i64, yes: Value, no: Value| {
            let c = t.b.ins().icmp_imm(IntCC::Equal, kind, kv);
            t.b.ins().select(c, yes, no)
        };
        let mut r = r_sub; // FK_CMP, FK_DEC, FK_NONE
        r = pick(self, 4, r_bt, r); // FK_BT
        r = pick(self, FK_TEST, r_test, r);
        r = pick(self, FK_ADD, r_add, r);
        r = pick(self, FK_INC, r_add, r);
        r = pick(self, 5, r_fcom, r); // FK_FCOM
        r = pick(self, FK_EFLAGS, r_eflags, r);
        // recomp_cond_cf: after INC/DEC the carry conditions read the preserved CF
        if matches!(cc, 8 | 9 | 10 | 11) {
            let zf_add = {
                let s = self.b.ins().iadd(a, b);
                let c = self.b.ins().icmp_imm(IntCC::Equal, s, 0);
                self.bool32(c)
            };
            let zf_sub = {
                let c = self.b.ins().icmp(IntCC::Equal, a, b);
                self.bool32(c)
            };
            let is_inc = self.b.ins().icmp_imm(IntCC::Equal, kind, FK_INC);
            let zf = self.b.ins().select(is_inc, zf_add, zf_sub);
            let cfnz = {
                let c = self.b.ins().icmp_imm(IntCC::NotEqual, cfin, 0);
                self.bool32(c)
            };
            let cfz = self.b.ins().bxor_imm(cfnz, 1);
            let pres = match cc {
                10 => cfnz,
                9 => cfz,
                8 => {
                    let nz = self.b.ins().bxor_imm(zf, 1);
                    self.b.ins().band(cfz, nz)
                }
                _ => self.b.ins().bor(cfnz, zf),
            };
            let incdec = {
                let i = self.b.ins().icmp_imm(IntCC::Equal, kind, FK_INC);
                let d = self.b.ins().icmp_imm(IntCC::Equal, kind, FK_DEC);
                self.b.ins().bor(i, d)
            };
            r = self.b.ins().select(incdec, pres, r);
        }
        r
    }

    /// lift.rs make_condition: an i32 0/1
    fn condition(&mut self, mnem: &str) -> R<Value> {
        let key = if let Some(r) = mnem.strip_prefix("cmov") {
            format!("j{r}")
        } else if let Some(r) = mnem.strip_prefix("set") {
            format!("j{r}")
        } else {
            mnem.to_string()
        };
        let (cmp_macro, test_macro) = cond_entry(&key).ok_or(Unsupported)?;
        let j = key.as_str();
        let cc = cond_code(j).ok_or(Unsupported)?;
        let setter = match self.flag_state {
            None => {
                // recomp_cond_cf(_flag_k, _flag_a, _flag_b, cc, _cf): inline (a kind that is a constant here folds),
                // or (FO2_CLIF_COND_HELPER set at lift time) the runtime's own function
                let (k, a, b, c) = (self.var(self.fk), self.var(self.fa), self.var(self.fb), self.var(self.cf));
                if std::env::var_os("FO2_CLIF_COND_HELPER").is_some() {
                    let ccv = self.c32(cc);
                    return Ok(self.call_helper("clif_rt_cond", &[I32; 5], &[I32], &[k, a, b, ccv, c]).unwrap());
                }
                return Ok(self.cond_generic(k, a, b, cc, c));
            }
            Some(s) => s,
        };
        let a = self.var(self.fa);
        let b = self.var(self.fb);
        let icmp = |t: &mut Self, c: IntCC, x: Value, y: Value| {
            let r = t.b.ins().icmp(c, x, y);
            t.bool32(r)
        };
        if (setter == "inc" || setter == "dec") && matches!(j, "jb" | "jae" | "ja" | "jbe") {
            let zf = if setter == "dec" {
                icmp(self, IntCC::Equal, a, b)
            } else {
                let sh = if self.insn_kind_shift() > 0 { self.insn_kind_shift() } else { 0 };
                self.cond_add(a, b, 0, sh)
            };
            let cfv = self.var(self.cf);
            let cfz = self.b.ins().icmp_imm(IntCC::Equal, cfv, 0);
            let cfz = self.bool32(cfz);
            let cfnz = self.b.ins().bxor_imm(cfz, 1);
            return Ok(match j {
                "jb" => cfnz,
                "jae" => cfz,
                "ja" => {
                    let nz = self.b.ins().bxor_imm(zf, 1);
                    self.b.ins().band(cfz, nz)
                }
                _ => self.b.ins().bor(cfnz, zf),
            });
        }
        if j == "jp" || j == "jnp" {
            let res = match setter {
                "cmp" | "sub" | "dec" => Some(self.b.ins().isub(a, b)),
                "add" | "inc" => Some(self.b.ins().iadd(a, b)),
                "test" | "and" | "or" | "xor" => Some(self.b.ins().band(a, b)),
                _ => None,
            };
            if let Some(res) = res {
                let w = self.flag_width.unwrap_or(32);
                let s = if w < 32 { self.b.ins().ushr_imm(res, (32 - w) as i64) } else { res };
                let pf = self.parity8(s);
                return Ok(if j == "jp" { pf } else { self.b.ins().bxor_imm(pf, 1) });
            }
        }
        if setter == "eflags" {
            if j == "jp" || j == "jnp" {
                let s = self.b.ins().ushr_imm(a, 2);
                let pf = self.b.ins().band_imm(s, 1);
                return Ok(if j == "jp" { pf } else { self.b.ins().bxor_imm(pf, 1) });
            }
            // recomp_cond(FK_EFLAGS, _flag_a, 0, cc)
            let k = self.c32(FK_EFLAGS);
            let z = self.c32(0);
            let cfv = self.var(self.cf);
            return Ok(self.cond_generic(k, a, z, cc, cfv));
        }
        if setter == "fcom" {
            // (_fpu_cmp OP 0), or (_fpu_cmp != 0) for the forms lift.rs does not map
            let c = { let x = self.x.as_ref().ok_or(Unsupported)?; x.cmp };
            let v = self.b.use_var(c);
            let jj = mnem.replace("set", "j").replace("cmov", "j");
            let cc2 = match jj.as_str() {
                "jb" | "jl" => IntCC::SignedLessThan,
                "jbe" | "jle" => IntCC::SignedLessThanOrEqual,
                "ja" | "jg" => IntCC::SignedGreaterThan,
                "jae" | "jge" => IntCC::SignedGreaterThanOrEqual,
                "je" | "jz" => IntCC::Equal,
                _ => IntCC::NotEqual,
            };
            let r = self.b.ins().icmp_imm(cc2, v, 0);
            return Ok(self.bool32(r));
        }
        let mac = |t: &mut Self, name: &str| -> Value {
            match name {
                "CMP_EQ" => icmp(t, IntCC::Equal, a, b),
                "CMP_NE" => icmp(t, IntCC::NotEqual, a, b),
                "CMP_B" => icmp(t, IntCC::UnsignedLessThan, a, b),
                "CMP_BE" => icmp(t, IntCC::UnsignedLessThanOrEqual, a, b),
                "CMP_A" => icmp(t, IntCC::UnsignedGreaterThan, a, b),
                "CMP_AE" => icmp(t, IntCC::UnsignedGreaterThanOrEqual, a, b),
                "CMP_L" => icmp(t, IntCC::SignedLessThan, a, b),
                "CMP_LE" => icmp(t, IntCC::SignedLessThanOrEqual, a, b),
                "CMP_G" => icmp(t, IntCC::SignedGreaterThan, a, b),
                "CMP_GE" => icmp(t, IntCC::SignedGreaterThanOrEqual, a, b),
                "CMP_S" | "CMP_NS" => {
                    let d = t.b.ins().isub(a, b);
                    let z = t.c32(0);
                    icmp(t, if name == "CMP_S" { IntCC::SignedLessThan } else { IntCC::SignedGreaterThanOrEqual }, d, z)
                }
                "CMP_O" | "CMP_P" => t.c32(0),
                "CMP_NO" | "CMP_NP" => t.c32(1),
                "TEST_Z" | "TEST_NZ" => {
                    let x = t.b.ins().band(a, b);
                    let z = t.c32(0);
                    icmp(t, if name == "TEST_Z" { IntCC::Equal } else { IntCC::NotEqual }, x, z)
                }
                "TEST_S" | "TEST_NS" => {
                    let x = t.b.ins().band(a, b);
                    let s = t.b.ins().ushr_imm(x, 31);
                    if name == "TEST_S" {
                        s
                    } else {
                        t.b.ins().bxor_imm(s, 1)
                    }
                }
                "TEST_G" | "TEST_LE" => {
                    let x = t.b.ins().band(a, b);
                    let z = t.c32(0);
                    let nz = icmp(t, IntCC::NotEqual, x, z);
                    let s = t.b.ins().ushr_imm(x, 31);
                    if name == "TEST_G" {
                        let ns = t.b.ins().bxor_imm(s, 1);
                        t.b.ins().band(nz, ns)
                    } else {
                        let zz = t.b.ins().bxor_imm(nz, 1);
                        t.b.ins().bor(zz, s)
                    }
                }
                _ => t.c32(0),
            }
        };
        Ok(match setter {
            "cmp" | "sub" | "dec" => mac(self, cmp_macro),
            "test" | "and" => {
                let t = match j {
                    "jbe" => Some("TEST_Z"),
                    "ja" => Some("TEST_NZ"),
                    "jg" => Some("TEST_G"),
                    "jle" => Some("TEST_LE"),
                    "jge" => Some("TEST_NS"),
                    "jl" => Some("TEST_S"),
                    _ => None,
                };
                match j {
                    "jb" => self.c32(0),
                    "jae" => self.c32(1),
                    _ => match t.or(test_macro) {
                        Some(n) => mac(self, n),
                        None => mac(self, cmp_macro),
                    },
                }
            }
            "or" | "xor" => match test_macro {
                Some(n) => mac(self, n),
                None => mac(self, cmp_macro),
            },
            "add" | "inc" => {
                // recomp_cond(_flag_k, a, b, cc): the kind is the ADD/INC just written, its narrow shift with it
                let sh = self.insn_kind_shift();
                self.cond_add(a, b, cc, sh)
            }
            _ => mac(self, cmp_macro),
        })
    }

    /// the FK_NARROW shift of the last capture (recomp_cond reads PF at r >> shift)
    fn insn_kind_shift(&self) -> i64 {
        match self.flag_width {
            Some(w) if w < 32 => (32 - w) as i64,
            _ => 0,
        }
    }

    // ---- calls (arm64_guest.h, a function out of the x87 window scheme)
    fn push32(&mut self, v: Value) {
        let sp = self.get(ESP);
        let sp = self.b.ins().iadd_imm(sp, -4);
        self.set(ESP, sp);
        self.mem_store(sp, 4, v);
    }
    fn pop32(&mut self) -> Value {
        let sp = self.get(ESP);
        let v = self.mem_load(sp, 4);
        let sp = self.b.ins().iadd_imm(sp, 4);
        self.set(ESP, sp);
        v
    }
    fn regs_out(&mut self) {
        for i in 0..8 {
            let v = self.get(i);
            self.cpu_store(v, OFF_REG[i]);
        }
        if self.x.is_some() {
            self.x87_int_out();
            self.lw_out();
        }
    }
    fn regs_in(&mut self) {
        for i in 0..8 {
            let v = self.cpu_load(OFF_REG[i]);
            self.set(i, v);
        }
        if self.x.is_some() {
            self.x87_int_in();
            self.lw_in();
        }
    }
    fn flags_out(&mut self) {
        for (v, off) in [(self.fk, OFF_FK), (self.fa, OFF_FA), (self.fb, OFF_FB), (self.cf, OFF_CF)] {
            let x = self.var(v);
            self.cpu_store(x, off);
        }
    }
    fn flags_in(&mut self) {
        for (v, off) in [(self.fk, OFF_FK), (self.fa, OFF_FA), (self.fb, OFF_FB), (self.cf, OFF_CF)] {
            let x = self.cpu_load(off);
            self.def(v, x);
        }
    }
    /// RECOMP_CALL(sub_t)
    fn call_direct(&mut self, t: u32) {
        let ra = self.c32(RETADDR);
        self.push32(ra);
        self.flags_out();
        self.regs_out();
        let f = self.func_ref(&format!("sub_{t:08X}"), Signature::new(CallConv::SystemV));
        self.b.ins().call(f, &[]);
        self.x87_call_delta();
        self.regs_in();
    }
    /// NFS_ICALL_RESOLVE: a two-entry inline cache per site (a zeroed 16-byte object), the runtime helper on a miss
    fn resolve(&mut self, va: Value) -> Value {
        let id: DataId = {
            let name = format!("{}{}_ic_{}", self.prefix, self.tag, *self.n_sites);
            *self.n_sites += 1;
            let id = self.module.declare_data(&name, Linkage::Local, true, false).unwrap();
            let mut d = DataDescription::new();
            d.define_zeroinit(16);
            d.set_align(16);
            self.module.define_data(id, &d).unwrap();
            id
        };
        let gv = self.module.declare_data_in_func(id, self.b.func);
        let site = self.b.ins().symbol_value(I64, gv);
        let e0 = self.b.ins().load(I64, self.mf, site, 0);
        let hi = self.b.ins().ushr_imm(e0, 32);
        let hi = self.b.ins().ireduce(I32, hi);
        let lo = self.b.ins().ireduce(I32, e0);
        let same = self.b.ins().icmp(IntCC::Equal, hi, va);
        let nz = self.b.ins().icmp_imm(IntCC::NotEqual, lo, 0);
        let hit = self.b.ins().band(same, nz);
        let hit_b = self.b.create_block();
        let miss_b = self.b.create_block();
        let done = self.b.create_block();
        self.b.append_block_param(done, I64);
        self.b.ins().brif(hit, hit_b, &[], miss_b, &[]);
        self.b.switch_to_block(hit_b);
        let f = self.b.ins().uextend(I64, lo);
        self.b.ins().jump(done, &[f.into()]);
        self.b.switch_to_block(miss_b);
        let f = self.call_helper("clif_rt_resolve", &[I32, I64], &[I64], &[va, site]).unwrap();
        self.b.ins().jump(done, &[f.into()]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }
    /// RECOMP_ICALL(va)
    fn icall(&mut self, va: Value) {
        let f = self.resolve(va);
        let some = self.b.create_block();
        let none = self.b.create_block();
        let done = self.b.create_block();
        self.b.ins().brif(f, some, &[], none, &[]);
        self.b.switch_to_block(some);
        let ra = self.c32(RETADDR);
        self.push32(ra);
        self.flags_out();
        self.regs_out();
        self.cpu_store(va, OFF_ICALL_VA);
        self.b.ins().call_indirect(self.sig_void, f, &[]);
        let d0 = self.x.as_ref().map(|x| x.depth);
        self.x87_call_delta();
        self.regs_in();
        let d1 = self.x.as_ref().map(|x| x.depth);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(none);
        if let Some(d) = d0 {
            self.x.as_mut().unwrap().depth = d;
        }
        let k = self.c32(0);
        self.call_helper("clif_rt_miss", &[I32, I32], &[], &[k, va]);
        let z = self.c32(0);
        self.set(EAX, z);
        // RECOMP_ICALL_LW's miss: if (l_lwon && d > 0) { l_fp_sp -= d; l_lw[l_fp_sp] = 0; l_lwi[l_fp_sp] = 0; l_fp_top += d; }
        if let (Some(d0), Some(d1)) = (d0, d1) {
            let d = d1 - d0;
            if d > 0 {
                self.x.as_mut().unwrap().depth = d1;
                let zf = self.b.ins().f64const(0.0);
                let zi = self.b.ins().iconst(I64, 0);
                let _ = self.set_st(0, zf);
                let _ = self.set_sti(0, zi);
                let top = self.x.as_ref().unwrap().top;
                let tv = self.b.use_var(top);
                let tv = self.b.ins().iadd_imm(tv, d as i64);
                self.b.def_var(top, tv);
            }
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }
    /// RECOMP_ITAIL(va); return;
    fn itail_return(&mut self, va: Value) {
        let f = self.resolve(va);
        let some = self.b.create_block();
        let none = self.b.create_block();
        self.b.ins().brif(f, some, &[], none, &[]);
        self.b.switch_to_block(some);
        self.flags_out();
        self.regs_out();
        self.cpu_store(va, OFF_ICALL_VA);
        self.b.ins().call_indirect(self.sig_void, f, &[]);
        // REGS_IN then RECOMP_RETURN's REGS_OUT write back what was just read
        self.b.ins().return_(&[]);
        self.b.switch_to_block(none);
        let is_ra = self.b.ins().icmp_imm(IntCC::Equal, va, RETADDR);
        let miss = self.b.create_block();
        let out = self.b.create_block();
        self.b.ins().brif(is_ra, out, &[], miss, &[]);
        self.b.switch_to_block(miss);
        let k = self.c32(1);
        self.call_helper("clif_rt_miss", &[I32, I32], &[], &[k, va]);
        self.b.ins().jump(out, &[]);
        self.b.switch_to_block(out);
        self.regs_out();
        self.b.ins().return_(&[]);
    }
    /// RECOMP_RETURN()
    fn ret(&mut self) {
        self.regs_out();
        self.b.ins().return_(&[]);
    }
    /// RECOMP_BACKEDGE(): every RECOMP_YIELD_EVERY back edges, the runtime's yield hook
    fn backedge(&mut self) {
        let n = self.cpu_load(OFF_BACKEDGES);
        let n = self.b.ins().iadd_imm(n, 1);
        self.cpu_store(n, OFF_BACKEDGES);
        let due = self.b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, n, YIELD_EVERY);
        let y = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(due, y, &[], go, &[]);
        self.b.switch_to_block(y);
        if self.x.is_some() {
            // the lw RECOMP_BACKEDGE: NFS_REGS_OUT_INT; g_cpu.fp_sp = l_g0 + (l_fp_sp - NFS_LWB); hook; NFS_REGS_IN_INT
            for i in 0..8 {
                let v = self.get(i);
                self.cpu_store(v, OFF_REG[i]);
            }
            self.x87_int_out();
            let (g0, d) = { let x = self.x.as_ref().unwrap(); (x.g0, x.depth) };
            let g = self.b.use_var(g0);
            let sp = self.b.ins().iadd_imm(g, -(d as i64));
            self.cpu_store(sp, OFF_FP_SP);
            self.call_helper("clif_rt_yield", &[], &[], &[]);
            for i in 0..8 {
                let v = self.cpu_load(OFF_REG[i]);
                self.set(i, v);
            }
            self.x87_int_in();
        } else {
            self.regs_out();
            self.call_helper("clif_rt_yield", &[], &[], &[]);
            self.regs_in();
        }
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
    }

    /// After a block terminator: the rest of the block is unreachable, new block for any following code
    fn dead_block(&mut self) {
        let b = self.b.create_block();
        self.b.switch_to_block(b);
        self.ended = true;
    }

    fn goto(&mut self, t: u32) {
        let bl = self.blocks[&t];
        self.b.ins().jump(bl, &[]);
    }

    // ---- one instruction (lift.rs lift_instruction / lift_one / lift_rest)
    fn insn(&mut self, i: &Ins) -> R<()> {
        self.captured = false;
        self.cur_addr = i.address;
        self.insn_flag_width = 32;
        let m = i.mnemonic.as_str();
        let o = &i.ops[..];
        // RECOMP_BACKEDGE before a backward jump to a label
        if m.starts_with('j') || m.starts_with("loop") {
            if let Some(t) = i.branch_target() {
                if t <= i.address && self.labels.contains(&t) {
                    self.backedge();
                }
            }
        }
        let is_set = m.starts_with("set");
        let is_cmov = m.starts_with("cmov");
        match m {
            _ if self.x.is_some() && !supported(i) && x87_delta(i).is_some() => self.x87_insn(i)?,
            _ if string_op(i).is_some() => self.string(i)?,
            "jecxz" | "jcxz" | "loop" | "loope" | "loopne" => {
                let t = o.first().filter(|x| x.kind == OP_IMM).map(|x| (x.imm as u64 & 0xFFFF_FFFF) as u32).ok_or(Unsupported)?;
                if !self.labels.contains(&t) {
                    return Err(Unsupported); // C: a goto to a label that is not there
                }
                let c = if m.starts_with("loop") {
                    // if (--ecx != 0 [&& _cf == 0]) goto L
                    let e = self.get(ECX);
                    let e = self.b.ins().iadd_imm(e, -1);
                    self.set(ECX, e);
                    let nz = self.b.ins().icmp_imm(IntCC::NotEqual, e, 0);
                    if m == "loop" {
                        nz
                    } else {
                        let cfv = self.var(self.cf);
                        let z = self.b.ins().icmp_imm(IntCC::Equal, cfv, 0);
                        self.b.ins().band(nz, z)
                    }
                } else {
                    let e = self.get(ECX);
                    let e = if m == "jcxz" { self.b.ins().band_imm(e, 0xFFFF) } else { e };
                    self.b.ins().icmp_imm(IntCC::Equal, e, 0)
                };
                let next = self.b.create_block();
                let tb = self.blocks[&t];
                self.b.ins().brif(c, tb, &[], next, &[]);
                self.b.switch_to_block(next);
            }
            "mov" | "movzx" if o.len() == 2 => {
                let v = self.read(&o[1])?;
                self.write(&o[0], v)?;
            }
            "movsx" if o.len() == 2 => {
                let v = self.read(&o[1])?;
                let n = self.b.ins().ireduce(if o[1].size == 1 { I8 } else { I16 }, v);
                let s = self.b.ins().sextend(I32, n);
                self.write(&o[0], s)?;
            }
            "lea" if o.len() == 2 && o[1].kind == OP_MEM => {
                let a = self.addr(&o[1])?;
                self.write(&o[0], a)?;
            }
            "xchg" if o.len() == 2 => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                self.write(&o[0], b)?;
                self.write(&o[1], a)?;
            }
            "bswap" if o.len() == 1 => {
                let v = self.read(&o[0])?;
                let r = self.b.ins().bswap(v);
                self.write(&o[0], r)?;
            }
            "push" if o.len() == 1 => {
                let v = self.read(&o[0])?;
                if op_bits(&o[0]) == 16 {
                    let sp = self.get(ESP);
                    let sp = self.b.ins().iadd_imm(sp, -2);
                    self.set(ESP, sp);
                    self.mem_store(sp, 2, v);
                } else {
                    self.push32(v);
                }
            }
            "pop" if o.len() == 1 => {
                if op_bits(&o[0]) == 16 {
                    let sp = self.get(ESP);
                    let v = self.mem_load(sp, 2);
                    let sp = self.b.ins().iadd_imm(sp, 2);
                    self.set(ESP, sp);
                    self.write(&o[0], v)?;
                } else if o[0].kind == OP_REG {
                    let v = self.pop32();
                    self.write(&o[0], v)?;
                } else {
                    if o[0].base == crate::lift::R_ESP || o[0].index == crate::lift::R_ESP {
                        return Err(Unsupported); // the order of the address and the pop is C's to choose
                    }
                    let v = self.pop32();
                    self.write(&o[0], v)?;
                }
            }
            "add" | "sub" if o.len() == 2 => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                self.capture(a, b, op_bits(&o[0]));
                let (fa, fb) = (self.var(self.fa), self.var(self.fb));
                if m == "add" {
                    let s = self.b.ins().iadd(fa, fb);
                    let c = self.b.ins().icmp(IntCC::UnsignedLessThan, s, fa);
                    let c = self.bool32(c);
                    self.def(self.cf, c);
                    let r = self.b.ins().iadd(a, b);
                    self.write(&o[0], r)?;
                    self.flag_state = Some("add");
                } else {
                    let c = self.b.ins().icmp(IntCC::UnsignedLessThan, fa, fb);
                    let c = self.bool32(c);
                    self.def(self.cf, c);
                    let r = self.b.ins().isub(a, b);
                    self.write(&o[0], r)?;
                    self.flag_state = Some("sub");
                }
            }
            "inc" | "dec" if o.len() == 1 => {
                let a = self.read(&o[0])?;
                let one = self.c32(1);
                self.capture(a, one, op_bits(&o[0]));
                let r = if m == "inc" { self.b.ins().iadd_imm(a, 1) } else { self.b.ins().iadd_imm(a, -1) };
                self.write(&o[0], r)?;
                self.flag_state = Some(if m == "inc" { "inc" } else { "dec" });
            }
            "neg" if o.len() == 1 => {
                let a = self.read(&o[0])?;
                let z = self.c32(0);
                self.capture(z, a, op_bits(&o[0]));
                let c = self.b.ins().icmp_imm(IntCC::NotEqual, a, 0);
                let c = self.bool32(c);
                self.def(self.cf, c);
                let r = self.b.ins().ineg(a);
                self.write(&o[0], r)?;
                self.flag_state = Some("sub");
            }
            "not" if o.len() == 1 => {
                let a = self.read(&o[0])?;
                let r = self.b.ins().bnot(a);
                self.write(&o[0], r)?;
            }
            "mul" | "imul" if o.len() == 1 => self.mul1(m, &o[0])?,
            "imul" if o.len() == 2 || o.len() == 3 => {
                let (x, y) = if o.len() == 2 { (self.read(&o[0])?, self.read(&o[1])?) } else { (self.read(&o[1])?, self.read(&o[2])?) };
                let r = self.b.ins().imul(x, y);
                self.write(&o[0], r)?;
            }
            "div" | "idiv" if o.len() == 1 => self.div1(m, &o[0])?,
            "and" | "test" if o.len() == 2 => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                self.capture(a, b, op_bits(&o[0]));
                if m == "and" {
                    let r = self.b.ins().band(a, b);
                    self.write(&o[0], r)?;
                }
                let z = self.c32(0);
                self.def(self.cf, z);
                self.flag_state = Some(if m == "and" { "and" } else { "test" });
            }
            "or" if o.len() == 2 => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                let x = self.b.ins().bor(a, b);
                self.capture(x, x, op_bits(&o[0]));
                self.write(&o[0], x)?;
                let z = self.c32(0);
                self.def(self.cf, z);
                self.flag_state = Some("or");
            }
            "xor" if o.len() == 2 => {
                if o[0].kind == OP_REG && o[1].kind == OP_REG && o[0].reg == o[1].reg {
                    let z = self.c32(0);
                    self.capture(z, z, op_bits(&o[0]));
                    self.write(&o[0], z)?;
                } else {
                    let a = self.read(&o[0])?;
                    let b = self.read(&o[1])?;
                    let x = self.b.ins().bxor(a, b);
                    self.capture(x, x, op_bits(&o[0]));
                    self.write(&o[0], x)?;
                }
                let z = self.c32(0);
                self.def(self.cf, z);
                self.flag_state = Some("xor");
            }
            "cmp" if o.len() == 2 => {
                let a = self.read(&o[0])?;
                let b = self.read(&o[1])?;
                self.capture(a, b, op_bits(&o[0]));
                let (fa, fb) = (self.var(self.fa), self.var(self.fb));
                let c = self.b.ins().icmp(IntCC::UnsignedLessThan, fa, fb);
                let c = self.bool32(c);
                self.def(self.cf, c);
                self.flag_state = Some("cmp");
            }
            "shl" | "sal" | "shr" | "sar" if o.len() == 2 => self.shift(m, o)?,
            "adc" | "sbb" if o.len() == 2 => self.adc_sbb(m, o)?,
            "cdq" => {
                let a = self.get(EAX);
                let s = self.b.ins().sshr_imm(a, 31);
                self.set(EDX, s);
            }
            "cwde" => {
                let a = self.get(EAX);
                let n = self.b.ins().ireduce(I16, a);
                let s = self.b.ins().sextend(I32, n);
                self.set(EAX, s);
            }
            "cwd" => {
                let a = self.get(EAX);
                let n = self.b.ins().ireduce(I16, a);
                let s = self.b.ins().sextend(I32, n);
                let neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, s, 0);
                let ff = self.c32(0xFFFF);
                let z = self.c32(0);
                let v = self.b.ins().select(neg, ff, z);
                self.set(EDX, v);
            }
            "cbw" => {
                let a = self.get(EAX);
                let n = self.b.ins().ireduce(I8, a);
                let s = self.b.ins().sextend(I32, n);
                let op = Op { kind: OP_REG, reg: 3, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: 2 };
                self.write(&op, s)?;
            }
            "cld" | "std" => {
                let v = self.c32(if m == "cld" { 1 } else { -1 });
                self.def(self.df, v);
            }
            "clc" | "stc" => {
                let v = self.c32(if m == "stc" { 1 } else { 0 });
                self.def(self.cf, v);
            }
            "leave" => {
                let bp = self.get(EBP);
                self.set(ESP, bp);
                let v = self.pop32();
                self.set(EBP, v);
            }
            "int3" => {
                self.ret();
                self.dead_block();
            }
            "call" if o.len() == 1 => {
                match i.branch_target().filter(|&t| t != 0) {
                    Some(t) if self.env.iat.contains_key(&t) || !self.env.lifted.contains(&t) => {
                        let va = self.c32(t as i64);
                        self.icall(va);
                    }
                    Some(t) => self.call_direct(t),
                    None => {
                        let va = if o[0].kind == OP_MEM {
                            let a = self.addr(&o[0])?;
                            self.mem_load(a, 4)
                        } else if o[0].kind == OP_REG {
                            self.read(&o[0])?
                        } else {
                            self.c32(0)
                        };
                        self.icall(va);
                    }
                }
                self.flags_in();
                self.flag_state = None;
            }
            "ret" => {
                let n = o.first().filter(|x| x.kind == OP_IMM).map_or(4, |x| 4 + x.imm);
                self.flags_out();
                let sp = self.get(ESP);
                let sp = self.b.ins().iadd_imm(sp, n);
                self.set(ESP, sp);
                self.ret();
                self.dead_block();
            }
            "jmp" if o.len() == 1 => {
                match i.branch_target().filter(|&t| t != 0) {
                    Some(t) if !self.labels.contains(&t) => {
                        let va = self.c32(t as i64);
                        self.itail_return(va);
                    }
                    Some(t) => self.goto(t),
                    None => {
                        let e = if o[0].kind == OP_MEM {
                            let a = self.addr(&o[0])?;
                            self.mem_load(a, 4)
                        } else if o[0].kind == OP_REG {
                            self.read(&o[0])?
                        } else {
                            return Err(Unsupported);
                        };
                        self.computed_jump(e);
                    }
                }
                self.dead_block();
            }
            _ if m.starts_with('j') => {
                let t = i.branch_target().filter(|&t| t != 0).ok_or(Unsupported)?;
                let c = self.condition(m)?;
                let next = self.b.create_block();
                if self.labels.contains(&t) {
                    let tb = self.blocks[&t];
                    self.b.ins().brif(c, tb, &[], next, &[]);
                } else {
                    let tail = self.b.create_block();
                    self.b.ins().brif(c, tail, &[], next, &[]);
                    self.b.switch_to_block(tail);
                    let va = self.c32(t as i64);
                    self.itail_return(va);
                }
                self.b.switch_to_block(next);
            }
            _ if is_set && o.len() == 1 => {
                let c = self.condition(m)?;
                self.write(&o[0], c)?;
            }
            _ if is_cmov && o.len() == 2 => {
                let c = self.condition(m)?;
                let yes = self.b.create_block();
                let done = self.b.create_block();
                self.b.ins().brif(c, yes, &[], done, &[]);
                self.b.switch_to_block(yes);
                let v = self.read(&o[1])?;
                self.write(&o[0], v)?;
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(done);
            }
            _ if m == "nop" || m.starts_with("nop") => {}
            _ => return Err(Unsupported),
        }
        // lift_instruction: a capture names its kind (narrow: with the left-align shift)
        if self.captured {
            if let Some(s) = self.flag_state {
                let mut k = flag_kind(s);
                if self.insn_flag_width < 32 {
                    k |= ((32 - self.insn_flag_width) as i64) << 8;
                }
                let kv = self.c32(k);
                self.def(self.fk, kv);
            }
        }
        Ok(())
    }

    fn step(&mut self, size: u32) -> Value {
        let d = self.var(self.df);
        self.b.ins().imul_imm(d, size as i64)
    }
    fn host64(&mut self, a: Value) -> Value {
        self.host(a)
    }

    /// lift.rs lift_rest's movs/stos/lods and cmps/scas, with or without rep
    fn string(&mut self, i: &Ins) -> R<()> {
        let (kind, esz, rep, stop) = string_op(i).ok_or(Unsupported)?;
        let (eax, ecx, esi, edi) = (0usize, 1usize, 5usize, 6usize);
        let acc = |t: &mut Self| {
            let a = t.get(eax);
            match esz {
                1 => t.b.ins().band_imm(a, 0xFF),
                2 => t.b.ins().band_imm(a, 0xFFFF),
                _ => a,
            }
        };
        match kind {
            "movs" | "stos" if rep => {
                let n = self.get(ecx);
                let bytes = self.b.ins().imul_imm(n, esz as i64);
                let d = self.var(self.df);
                let fwd = self.b.ins().icmp_imm(IntCC::SignedGreaterThan, d, 0);
                let (fb, bb, done) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(fwd, fb, &[], bb, &[]);
                for (blk, forward) in [(fb, true), (bb, false)] {
                    self.b.switch_to_block(blk);
                    let (di, si) = (self.get(edi), self.get(esi));
                    let (pd, ps) = if forward {
                        (di, si)
                    } else {
                        let x = self.b.ins().isub(di, bytes);
                        let y = self.b.ins().isub(si, bytes);
                        (self.b.ins().iadd_imm(x, esz as i64), self.b.ins().iadd_imm(y, esz as i64))
                    };
                    let hd = self.host64(pd);
                    if kind == "movs" {
                        let hs = self.host64(ps);
                        let nb = self.b.ins().uextend(I64, bytes);
                        self.call_helper("memmove", &[I64, I64, I64], &[I64], &[hd, hs, nb]);
                        let si2 = if forward { self.b.ins().iadd(si, bytes) } else { self.b.ins().isub(si, bytes) };
                        self.set(esi, si2);
                    } else {
                        let v = acc(self);
                        match esz {
                            1 => {
                                let n64 = self.b.ins().uextend(I64, n);
                                self.call_helper("memset", &[I64, I32, I64], &[I64], &[hd, v, n64]);
                            }
                            2 => {
                                self.call_helper("clif_rt_memset16", &[I64, I32, I32], &[], &[hd, v, n]);
                            }
                            _ => {
                                self.call_helper("clif_rt_memset32", &[I64, I32, I32], &[], &[hd, v, n]);
                            }
                        }
                    }
                    let di2 = if forward { self.b.ins().iadd(di, bytes) } else { self.b.ins().isub(di, bytes) };
                    self.set(edi, di2);
                    self.b.ins().jump(done, &[]);
                }
                self.b.switch_to_block(done);
                let z = self.c32(0);
                self.set(ecx, z);
            }
            "movs" => {
                let si = self.get(esi);
                let v = self.mem_load(si, esz);
                let di = self.get(edi);
                self.mem_store(di, esz, v);
                let s = self.step(esz);
                let si2 = self.b.ins().iadd(si, s);
                let di2 = self.b.ins().iadd(di, s);
                self.set(esi, si2);
                self.set(edi, di2);
            }
            "stos" => {
                let v = acc(self);
                let di = self.get(edi);
                self.mem_store(di, esz, v);
                let s = self.step(esz);
                let di2 = self.b.ins().iadd(di, s);
                self.set(edi, di2);
            }
            "lods" => {
                let si = self.get(esi);
                let v = self.mem_load(si, esz);
                let reg = match esz {
                    1 => 2,  // al
                    2 => 3,  // ax
                    _ => 19, // eax
                };
                let op = Op { kind: OP_REG, reg, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: esz as u8 };
                self.write(&op, v)?;
                let s = self.step(esz);
                let si = self.get(esi);
                let si2 = self.b.ins().iadd(si, s);
                self.set(esi, si2);
            }
            _ if !rep => {
                // cmps/scas: _a = MEM(esi) or the accumulator, _b = MEM(edi), then the pointers move
                let a = if kind == "cmps" {
                    let si = self.get(esi);
                    self.mem_load(si, esz)
                } else {
                    acc(self)
                };
                let di = self.get(edi);
                let b = self.mem_load(di, esz);
                let s = self.step(esz);
                if kind == "cmps" {
                    let si = self.get(esi);
                    let si2 = self.b.ins().iadd(si, s);
                    self.set(esi, si2);
                }
                let di2 = self.b.ins().iadd(di, s);
                self.set(edi, di2);
                self.def(self.fa, a);
                self.def(self.fb, b);
                let c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b);
                let c = self.bool32(c);
                self.def(self.cf, c);
                self.flag_state = Some("cmp");
                self.captured = true; // _flag_k = FK_CMP after it (no narrow shift: no capture width)
            }
            _ => {
                // if (ecx) { _a = _b = 0; while (ecx) { load; ecx--; if (stop) break; } flags = (_a, _b) FK_CMP }
                let va = self.b.declare_var(I32);
                let vb = self.b.declare_var(I32);
                let z = self.c32(0);
                self.def(va, z);
                self.def(vb, z);
                let (head, body, after, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
                let e = self.get(ecx);
                self.b.ins().brif(e, head, &[], join, &[]);
                self.b.switch_to_block(head);
                let e = self.get(ecx);
                self.b.ins().brif(e, body, &[], after, &[]);
                self.b.switch_to_block(body);
                let a = if kind == "cmps" {
                    let si = self.get(esi);
                    self.mem_load(si, esz)
                } else {
                    acc(self)
                };
                let di = self.get(edi);
                let b = self.mem_load(di, esz);
                let s = self.step(esz);
                if kind == "cmps" {
                    let si = self.get(esi);
                    let si2 = self.b.ins().iadd(si, s);
                    self.set(esi, si2);
                }
                let di2 = self.b.ins().iadd(di, s);
                self.set(edi, di2);
                self.def(va, a);
                self.def(vb, b);
                let e = self.get(ecx);
                let e = self.b.ins().iadd_imm(e, -1);
                self.set(ecx, e);
                let brk = self.b.ins().icmp(if stop == Some("eq") { IntCC::Equal } else { IntCC::NotEqual }, a, b);
                self.b.ins().brif(brk, after, &[], head, &[]);
                self.b.switch_to_block(after);
                let (a, b) = (self.var(va), self.var(vb));
                self.def(self.fa, a);
                self.def(self.fb, b);
                let c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b);
                let c = self.bool32(c);
                self.def(self.cf, c);
                let k = self.c32(FK_CMP);
                self.def(self.fk, k);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                self.flag_state = None;
            }
        }
        Ok(())
    }

    fn computed_jump(&mut self, e: Value) {
        let mut arms: Vec<u32> = self.jump_targets.iter().copied().filter(|a| self.labels.contains(a)).collect();
        arms.sort_unstable();
        arms.dedup();
        if arms.is_empty() {
            self.itail_return(e);
            return;
        }
        let default = self.b.create_block();
        let mut sw = Switch::new();
        for &a in &arms {
            sw.set_entry(a as u128, self.blocks[&a]);
        }
        sw.emit(&mut self.b, e, default);
        self.b.switch_to_block(default);
        self.itail_return(e);
    }

    fn mul1(&mut self, m: &str, o: &Op) -> R<()> {
        let a = self.read(o)?;
        let w = o.size;
        let eax = self.get(EAX);
        let ov;
        if w == 1 {
            let (x, y) = if m == "mul" {
                (self.b.ins().band_imm(eax, 0xFF), self.b.ins().band_imm(a, 0xFF))
            } else {
                let x8 = self.b.ins().ireduce(I8, eax);
                let y8 = self.b.ins().ireduce(I8, a);
                (self.b.ins().sextend(I32, x8), self.b.ins().sextend(I32, y8))
            };
            let r = self.b.ins().imul(x, y);
            let op16 = Op { kind: OP_REG, reg: 3, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: 2 };
            self.write(&op16, r)?;
            ov = if m == "mul" {
                let h = self.b.ins().ushr_imm(r, 8);
                self.b.ins().icmp_imm(IntCC::NotEqual, h, 0)
            } else {
                let r8 = self.b.ins().ireduce(I8, r);
                let r8 = self.b.ins().sextend(I32, r8);
                self.b.ins().icmp(IntCC::NotEqual, r, r8)
            };
        } else if w == 2 {
            let (x, y) = if m == "mul" {
                (self.b.ins().band_imm(eax, 0xFFFF), self.b.ins().band_imm(a, 0xFFFF))
            } else {
                let x16 = self.b.ins().ireduce(I16, eax);
                let y16 = self.b.ins().ireduce(I16, a);
                (self.b.ins().sextend(I32, x16), self.b.ins().sextend(I32, y16))
            };
            let r = self.b.ins().imul(x, y);
            let ax = Op { kind: OP_REG, reg: 3, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: 2 };
            let dx = Op { kind: OP_REG, reg: 18, imm: 0, base: 0, index: 0, scale: 0, disp: 0, segment: 0, size: 2 };
            self.write(&ax, r)?;
            let hi = if m == "mul" { self.b.ins().ushr_imm(r, 16) } else { self.b.ins().sshr_imm(r, 16) };
            self.write(&dx, hi)?;
            ov = if m == "mul" {
                let h = self.b.ins().ushr_imm(r, 16);
                self.b.ins().icmp_imm(IntCC::NotEqual, h, 0)
            } else {
                let r16 = self.b.ins().ireduce(I16, r);
                let r16 = self.b.ins().sextend(I32, r16);
                self.b.ins().icmp(IntCC::NotEqual, r, r16)
            };
        } else {
            let (x, y) = if m == "mul" { (self.b.ins().uextend(I64, eax), self.b.ins().uextend(I64, a)) } else { (self.b.ins().sextend(I64, eax), self.b.ins().sextend(I64, a)) };
            let r = self.b.ins().imul(x, y);
            let lo = self.b.ins().ireduce(I32, r);
            let hi = self.b.ins().ushr_imm(r, 32);
            let hi = self.b.ins().ireduce(I32, hi);
            self.set(EAX, lo);
            self.set(EDX, hi);
            ov = if m == "mul" {
                self.b.ins().icmp_imm(IntCC::NotEqual, hi, 0)
            } else {
                let s = self.b.ins().sextend(I64, lo);
                self.b.ins().icmp(IntCC::NotEqual, r, s)
            };
        }
        // _flag_k = FK_EFLAGS; _flag_a = _ov ? 0x801u : 0u; _flag_b = 0; _cf = _ov;
        let ov32 = self.bool32(ov);
        let k = self.c32(FK_EFLAGS);
        self.def(self.fk, k);
        let f801 = self.c32(0x801);
        let z = self.c32(0);
        let fa = self.b.ins().select(ov, f801, z);
        self.def(self.fa, fa);
        self.def(self.fb, z);
        self.def(self.cf, ov32);
        self.flag_state = None;
        Ok(())
    }

    fn div1(&mut self, m: &str, o: &Op) -> R<()> {
        let d = self.read(o)?;
        let w = o.size;
        let eax = self.get(EAX);
        let edx = self.get(EDX);
        let z32 = self.c32(0);
        if w == 4 {
            if m == "div" {
                // if (_dv) { eax = dividend / dv; edx = dividend % dv; } else { eax = 0; edx = 0; }
                let hi = self.b.ins().uextend(I64, edx);
                let hi = self.b.ins().ishl_imm(hi, 32);
                let lo = self.b.ins().uextend(I64, eax);
                let n = self.b.ins().bor(hi, lo);
                let dv = self.b.ins().uextend(I64, d);
                let ok = self.b.ins().icmp_imm(IntCC::NotEqual, dv, 0);
                let one = self.b.ins().iconst(I64, 1);
                let sd = self.b.ins().select(ok, dv, one);
                let q = self.b.ins().udiv(n, sd);
                let r = self.b.ins().urem(n, sd);
                let q = self.b.ins().ireduce(I32, q);
                let r = self.b.ins().ireduce(I32, r);
                let q = self.b.ins().select(ok, q, z32);
                let r = self.b.ins().select(ok, r, z32);
                self.set(EAX, q);
                self.set(EDX, r);
            } else {
                let hi = self.b.ins().sextend(I64, edx);
                let hi = self.b.ins().ishl_imm(hi, 32);
                let lo = self.b.ins().uextend(I64, eax);
                let n = self.b.ins().bor(hi, lo);
                let dv = self.b.ins().sextend(I64, d);
                let nz = self.b.ins().icmp_imm(IntCC::NotEqual, dv, 0);
                let m1 = self.b.ins().icmp_imm(IntCC::Equal, dv, -1);
                let mn = self.b.ins().icmp_imm(IntCC::Equal, n, i64::MIN);
                let bad = self.b.ins().band(m1, mn);
                let good = self.b.ins().bnot(bad);
                let ok = self.b.ins().band(nz, good);
                let one = self.b.ins().iconst(I64, 1);
                let sd = self.b.ins().select(ok, dv, one);
                let q = self.b.ins().sdiv(n, sd);
                let r = self.b.ins().srem(n, sd);
                let q = self.b.ins().ireduce(I32, q);
                let r = self.b.ins().ireduce(I32, r);
                let q = self.b.ins().select(ok, q, z32);
                let r = self.b.ins().select(ok, r, z32);
                self.set(EAX, q);
                self.set(EDX, r);
            }
            return Ok(());
        }
        // the 8- and 16-bit forms: rare, left to C
        let _ = (d, m);
        Err(Unsupported)
    }

    fn shift(&mut self, m: &str, o: &[Op]) -> R<()> {
        let a = self.read(&o[0])?;
        let w = op_bits(&o[0]) as i64;
        let top = w - 1;
        let one = self.c32(1);
        let zero = self.c32(0);
        // count: an immediate (& 31) or (reg & 31)
        let (cnt, n): (Value, Option<i64>) = if o[1].kind == OP_IMM {
            let n = o[1].imm & 31;
            (self.c32(n), Some(n))
        } else {
            let c = self.read(&o[1])?;
            (self.b.ins().band_imm(c, 31), None)
        };
        let kind = match m {
            "shr" => "right",
            "sar" => "arith",
            _ => "left",
        };
        let res = match kind {
            "right" => self.b.ins().ushr(a, cnt),
            "arith" => self.b.ins().sshr(a, cnt),
            _ => self.b.ins().ishl(a, cnt),
        };
        if n == Some(0) {
            // `if (0u) ...`: nothing but the (unchanged) write
            self.write(&o[0], res)?;
            self.flag_state = None;
            return Ok(());
        }
        // shift_out_cf
        let wv = self.c32(w);
        let cf_new = match (n, kind) {
            (Some(n), "left") => {
                if n <= w {
                    let s = self.b.ins().ushr_imm(a, w - n);
                    self.b.ins().band_imm(s, 1)
                } else {
                    zero
                }
            }
            (Some(n), "right") => {
                if n <= w {
                    let s = self.b.ins().ushr_imm(a, n - 1);
                    self.b.ins().band_imm(s, 1)
                } else {
                    zero
                }
            }
            (Some(n), _) => {
                let s = self.b.ins().ushr_imm(a, if n <= w { n - 1 } else { top });
                self.b.ins().band_imm(s, 1)
            }
            (None, k) => {
                let le = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, cnt, wv);
                let inner = match k {
                    "left" => {
                        let sh = self.b.ins().isub(wv, cnt);
                        let s = self.b.ins().ushr(a, sh);
                        self.b.ins().band_imm(s, 1)
                    }
                    _ => {
                        let sh = self.b.ins().isub(cnt, one);
                        let s = self.b.ins().ushr(a, sh);
                        self.b.ins().band_imm(s, 1)
                    }
                };
                let other = if k == "arith" {
                    let s = self.b.ins().ushr_imm(a, top);
                    self.b.ins().band_imm(s, 1)
                } else {
                    zero
                };
                self.b.ins().select(le, inner, other)
            }
        };
        let live = self.b.ins().icmp_imm(IntCC::NotEqual, cnt, 0);
        let old_cf = self.var(self.cf);
        let cf = self.b.ins().select(live, cf_new, old_cf);
        self.def(self.cf, cf);
        // shift_flags: if (count) { _flag_a = recomp_flags_pack(aligned, _cf, 0, 0); _flag_b = 0; _flag_k = FK_EFLAGS; }
        let aligned = if w >= 32 { res } else { self.b.ins().ishl_imm(res, 32 - w) };
        let packed = self.flags_pack(aligned, cf, zero, zero);
        let (ofa, ofb, ofk) = (self.var(self.fa), self.var(self.fb), self.var(self.fk));
        let fa = self.b.ins().select(live, packed, ofa);
        let fb = self.b.ins().select(live, zero, ofb);
        let ke = self.c32(FK_EFLAGS);
        let fk = self.b.ins().select(live, ke, ofk);
        self.def(self.fa, fa);
        self.def(self.fb, fb);
        self.def(self.fk, fk);
        self.write(&o[0], res)?;
        self.flag_state = None;
        Ok(())
    }

    fn adc_sbb(&mut self, m: &str, o: &[Op]) -> R<()> {
        let a = self.read(&o[0])?;
        let b = self.read(&o[1])?;
        // recomp_carry(_flag_k, _flag_a, _flag_b, _cf)
        let (k, fa, fb, cf) = (self.var(self.fk), self.var(self.fa), self.var(self.fb), self.var(self.cf));
        let kind = self.b.ins().band_imm(k, 0xFF);
        let s = self.b.ins().iadd(fa, fb);
        let add_c = self.b.ins().icmp(IntCC::UnsignedLessThan, s, fa);
        let add_c = self.bool32(add_c);
        let cmp_c = self.b.ins().icmp(IntCC::UnsignedLessThan, fa, fb);
        let cmp_c = self.bool32(cmp_c);
        let is_add = self.b.ins().icmp_imm(IntCC::Equal, kind, FK_ADD);
        let is_cmp = self.b.ins().icmp_imm(IntCC::Equal, kind, FK_CMP);
        let c1 = self.b.ins().select(is_cmp, cmp_c, cf);
        let c = self.b.ins().select(is_add, add_c, c1);
        let zero = self.c32(0);
        let (r, cfo, of);
        if m == "adc" {
            let ab = self.b.ins().iadd(a, b);
            r = self.b.ins().iadd(ab, c);
            self.write(&o[0], r)?;
            // c ? (r <= a) : (r < a)
            let le = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, r, a);
            let lt = self.b.ins().icmp(IntCC::UnsignedLessThan, r, a);
            let cnz = self.b.ins().icmp_imm(IntCC::NotEqual, c, 0);
            let x = self.b.ins().select(cnz, le, lt);
            cfo = self.bool32(x);
            let axb = self.b.ins().bxor(a, b);
            let n = self.b.ins().bnot(axb);
            let axr = self.b.ins().bxor(a, r);
            let t = self.b.ins().band(n, axr);
            of = self.b.ins().ushr_imm(t, 31);
        } else {
            let ab = self.b.ins().isub(a, b);
            r = self.b.ins().isub(ab, c);
            let same = o[0].kind == OP_REG && o[1].kind == OP_REG && o[0].reg == o[1].reg;
            let value = if same {
                let cnz = self.b.ins().icmp_imm(IntCC::NotEqual, c, 0);
                let ff = self.c32(0xFFFF_FFFF);
                self.b.ins().select(cnz, ff, zero)
            } else {
                r
            };
            self.write(&o[0], value)?;
            let le = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, a, b);
            let lt = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b);
            let cnz = self.b.ins().icmp_imm(IntCC::NotEqual, c, 0);
            let x = self.b.ins().select(cnz, le, lt);
            cfo = self.bool32(x);
            let axb = self.b.ins().bxor(a, b);
            let axr = self.b.ins().bxor(a, r);
            let t = self.b.ins().band(axb, axr);
            of = self.b.ins().ushr_imm(t, 31);
        }
        // af = ((a ^ b ^ r) >> 4) & 1
        let x = self.b.ins().bxor(a, b);
        let x = self.b.ins().bxor(x, r);
        let af = self.b.ins().ushr_imm(x, 4);
        let e = self.flags_pack(r, cfo, af, of);
        self.def(self.fa, e);
        self.def(self.fb, zero);
        let ke = self.c32(FK_EFLAGS);
        self.def(self.fk, ke);
        let c1 = self.b.ins().band_imm(e, 1);
        self.def(self.cf, c1);
        self.flag_state = None;
        Ok(())
    }

    /// lift.rs lift_function, one entry (no merged groups here)
    fn function(&mut self, f: &LFunc, extra: &[u32]) -> R<()> {
        // RECOMP_REGS_LOCALS + RECOMP_ENTER (FLAGS_IN); int _df = 1
        for i in 0..8 {
            let v = self.cpu_load(OFF_REG[i]);
            self.set(i, v);
        }
        if self.x.is_some() {
            self.x87_enter();
        }
        self.flags_in();
        let one = self.c32(1);
        self.def(self.df, one);
        if !extra.is_empty() {
            // lift_group: const uint32_t _ge = RECOMP_GROUP_SEL(); if (_ge == X) goto L_X; ... goto L_lead;
            let ge = self.call_helper("clif_rt_grp_sel", &[], &[I32], &[]).unwrap();
            for &x in extra {
                if !self.labels.contains(&x) {
                    return Err(Unsupported);
                }
                let c = self.b.ins().icmp_imm(IntCC::Equal, ge, x as i64);
                let next = self.b.create_block();
                let xb = self.blocks[&x];
                let dd = self.x.as_ref().and_then(|s| s.entry_depth.get(&x).copied()).unwrap_or(0);
                if dd != 0 {
                    // if (_ge == X) { NFS_LW_ENTRY_AT(D); goto L_X; }
                    let eb = self.b.create_block();
                    self.b.ins().brif(c, eb, &[], next, &[]);
                    self.b.switch_to_block(eb);
                    self.x87_entry_at(dd);
                    self.b.ins().jump(xb, &[]);
                } else {
                    self.b.ins().brif(c, xb, &[], next, &[]);
                }
                self.b.switch_to_block(next);
            }
            if !self.labels.contains(&f.address) {
                return Err(Unsupported);
            }
            self.goto(f.address);
        } else {
            let first = f.blocks[0].start;
            let start = if self.labels.contains(&f.address) { f.address } else { first };
            self.goto(start);
        }
        let mut targeted: FxSet<u32> = FxSet::default();
        for b in &f.blocks {
            for i in &b.instructions {
                if i.mnemonic.starts_with('j') || i.mnemonic.starts_with("loop") {
                    if let Some(t) = i.branch_target() {
                        targeted.insert(t);
                    }
                }
            }
        }
        let mut prev_end: Option<u32> = None;
        let mut prev_was_jcc = false;
        for (k, bl) in f.blocks.iter().enumerate() {
            let carry = prev_was_jcc && prev_end == Some(bl.start) && !targeted.contains(&bl.start);
            if !carry {
                self.flag_state = None;
            }
            let last = bl.instructions.last();
            prev_was_jcc = last.map_or(false, |l| l.mnemonic.starts_with('j') && l.mnemonic != "jmp");
            prev_end = last.map(|l| l.address + l.size);
            let me = self.blocks[&bl.start];
            self.b.switch_to_block(me);
            self.ended = false;
            if let Some(x) = self.x.as_mut() {
                x.depth = x.block_depth.get(&bl.start).copied().unwrap_or(0);
            }
            for i in &bl.instructions {
                self.insn(i)?;
            }
            // fall through into the next block, or off the end of the function (C: a plain return, no REGS_OUT)
            match f.blocks.get(k + 1) {
                Some(nb) => self.goto(nb.start),
                None => {
                    self.b.ins().return_(&[]);
                }
            }
        }
        Ok(())
    }
}

// ===================================================================================================================
// x87 in the local window scheme (NFS_X87_LW, arm64_guest.h): the C keeps the stack in `l_lw[NFS_LWB + 8]` (and the
// int64 shadows in `l_lwi`) indexed by `l_fp_sp`, a depth the lw analysis proves constant at every statement, so
// clang resolves each slot to a register. Here the depth is tracked while translating (Tr::depth_prepass gives every
// block its depth) and each of the 24 slots is a Cranelift variable. Calls, returns and loop yields copy the window
// as NFS_LW_OUT / NFS_LW_IN do, unrolled for the depth at that point.
// ===================================================================================================================

/// What the lw analysis decided for a function (nfs_lw_info.json) and its callees' depth changes (nfs_lw.h)
pub struct LwInfo {
    pub k: i32,
    pub icd: Vec<i32>,
    pub cgs: Vec<(String, i32)>,
    pub entry_depths: Vec<(u32, i32)>,
}

pub struct X87 {
    lw: [Variable; 24],
    lwi: [Variable; 24],
    lws: [Variable; 8],
    lwis: [Variable; 8],
    g0: Variable,
    top: Variable,
    cw: Variable,
    cmp: Variable,
    lwk: i32,
    depth: i32,
    pending: i32,
    call_delta: FxMap<u32, i32>,
    block_depth: FxMap<u32, i32>,
    entry_depth: FxMap<u32, i32>,
}

/// The x87 instructions this backend covers, with the number of slots each pushes (+) or pops (-) in lift.rs's C
fn x87_delta(i: &Ins) -> Option<i32> {
    let m = i.mnemonic.as_str();
    let o = &i.ops;
    let st_ok = o.iter().all(|x| x.kind != OP_REG || (crate::lift::R_ST0..=crate::lift::R_ST0 + 7).contains(&x.reg) || reg32(x.reg).is_some() || reg16(x.reg).is_some());
    let mem_ok = o.iter().all(|x| x.kind != OP_MEM || ((x.base == 0 || reg32(x.base).is_some()) && (x.index == 0 || reg32(x.index).is_some())));
    if !st_ok || !mem_ok {
        return None;
    }
    let mem0 = o.first().map_or(false, |x| x.kind == OP_MEM);
    Some(match m {
        "fld" => {
            if o.is_empty() {
                0
            } else {
                1
            }
        }
        "fild" => {
            if mem0 {
                1
            } else {
                0
            }
        }
        "fstp" => {
            if o.is_empty() {
                0
            } else {
                -1
            }
        }
        "fistp" => {
            if mem0 {
                -1
            } else {
                0
            }
        }
        "fst" | "fist" | "fadd" | "fsub" | "fmul" | "fdiv" | "fsubr" | "fdivr" | "fchs" | "fabs" | "fimul" | "fiadd" | "fisub"
        | "fisubr" | "fidiv" | "fidivr" | "fsqrt" | "fxch" | "ffree" | "ffreep" | "fcom" | "fucom" | "fnstsw" | "fstsw" | "ftst"
        | "f2xm1" | "fprem" | "fprem1" | "fscale" | "fsin" | "fcos" | "frndint" | "fnstcw" | "fstcw" | "fldcw" | "wait"
        | "fwait" | "fxam" | "sahf" | "fnclex" | "fclex" | "fcomi" | "fucomi" => 0,
        "faddp" | "fsubp" | "fmulp" | "fdivp" | "fsubrp" | "fdivrp" | "fincstp" | "fcomp" | "fucomp" | "fyl2x" | "fyl2xp1"
        | "fpatan" | "fcompi" | "fucompi" | "fcomip" | "fucomip" => -1,
        "fcompp" | "fucompp" => -2,
        "fdecstp" | "fld1" | "fldz" | "fldpi" | "fldl2e" | "fldl2t" | "fldln2" | "fldlg2" | "fptan" | "fsincos" => 1,
        _ if m.starts_with("fcmov") => 0,
        _ => return None,
    })
}

impl Backend {
    /// An x87 function (or a merged group's body) in the local window scheme, compiled after the lw analysis with
    /// what it decided. `fpd`: NFS_FPD_sub_X of every function (nfs_lw.h).
    pub fn try_x87(&mut self, f: &LFunc, env: &Env, extra: &[u32], info: &LwInfo, fpd: &FxMap<u32, i32>) -> bool {
        for b in &f.blocks {
            for i in &b.instructions {
                if env.hook_sites.contains(&i.address) || !(supported(i) || x87_delta(i).is_some()) {
                    return false;
                }
                if i.mnemonic == "call" {
                    if let Some(t) = i.branch_target() {
                        if env.rewritten_calls.contains(&t) {
                            return false;
                        }
                    }
                }
            }
        }
        if f.blocks.is_empty() {
            return false;
        }
        self.ctx.clear();
        self.ctx.func = ir::Function::with_name_signature(UserFuncName::user(0, f.address), self.sig_cpu.clone());
        let r = {
            let mut tr = Tr::new(self, f, env);
            let r = tr.x87_setup(f, extra, info, fpd).and_then(|_| tr.function(f, extra));
            if r.is_ok() {
                tr.b.seal_all_blocks();
                tr.b.finalize(tr.cfg);
            }
            r
        };
        if r.is_err() {
            self.fbc = FunctionBuilderContext::new();
            return false;
        }
        let name = format!("clif_sub_{:08X}", f.address);
        let id = self.module.declare_function(&name, Linkage::Export, &self.sig_cpu).unwrap();
        match self.module.define_function(id, &mut self.ctx) {
            Ok(()) => {
                self.compiled.push(f.address);
                true
            }
            Err(e) => {
                eprintln!("[clif] sub_{:08X}: {e:?}", f.address);
                false
            }
        }
    }
}

impl<'a, 'e> Tr<'a, 'e> {
    /// The window's variables, every call's depth change (in the C's text order, as lw apply assigned the guesses)
    /// and every block's depth at entry.
    fn x87_setup(&mut self, f: &LFunc, extra: &[u32], info: &LwInfo, fpd: &FxMap<u32, i32>) -> R<()> {
        if info.k != 0 && info.k != 8 {
            return Err(Unsupported);
        }
        let mut v24 = || [0; 24].map(|_| self.b.declare_var(F64));
        let lw = v24();
        let lwi = [0; 24].map(|_| self.b.declare_var(I64));
        let lws = [0; 8].map(|_| self.b.declare_var(F64));
        let lwis = [0; 8].map(|_| self.b.declare_var(I64));
        let (g0, top, cw, cmp) = (self.b.declare_var(I32), self.b.declare_var(I32), self.b.declare_var(I32), self.b.declare_var(I32));
        // call depth changes in text order: icd for every RECOMP_ICALL, cgs for the calls whose callee's change was
        // guessed, NFS_FPD_sub_X for the others
        let mut call_delta: FxMap<u32, i32> = FxMap::default();
        let mut icd = info.icd.iter();
        let mut cgs_left: FxMap<String, std::collections::VecDeque<i32>> = FxMap::default();
        for (n, d) in &info.cgs {
            cgs_left.entry(n.clone()).or_default().push_back(*d);
        }
        for b in &f.blocks {
            for i in &b.instructions {
                if i.mnemonic != "call" {
                    continue;
                }
                let direct = i.branch_target().filter(|&t| t != 0 && !self.env.iat.contains_key(&t) && self.env.lifted.contains(&t));
                let d = match direct {
                    Some(t) => {
                        let name = format!("sub_{t:08X}");
                        match cgs_left.get_mut(&name) {
                            Some(q) => q.pop_front().ok_or(Unsupported)?,
                            None => fpd.get(&t).copied().unwrap_or(0),
                        }
                    }
                    None => *icd.next().ok_or(Unsupported)?,
                };
                if direct.is_none() && d < 0 {
                    return Err(Unsupported); // the miss path would leave another depth than the hit
                }
                call_delta.insert(i.address, d);
            }
        }
        if icd.next().is_some() || cgs_left.values().any(|q| !q.is_empty()) {
            return Err(Unsupported);
        }
        let entry_depth: FxMap<u32, i32> = info.entry_depths.iter().copied().collect();
        self.x = Some(X87 { lw, lwi, lws, lwis, g0, top, cw, cmp, lwk: info.k, depth: 0, pending: 0, call_delta, block_depth: FxMap::default(), entry_depth });
        let bd = self.depth_prepass(f, extra)?;
        self.x.as_mut().unwrap().block_depth = bd;
        Ok(())
    }

    /// Every block's x87 depth at entry, by flow from the entries (0, or a group entry's depth); a conflict is out
    fn depth_prepass(&self, f: &LFunc, extra: &[u32]) -> R<FxMap<u32, i32>> {
        let x = self.x.as_ref().unwrap();
        let idx: FxMap<u32, usize> = f.blocks.iter().enumerate().map(|(k, b)| (b.start, k)).collect();
        let mut depth: FxMap<u32, i32> = FxMap::default();
        let mut work: Vec<(u32, i32)> = Vec::new();
        let start = if self.labels.contains(&f.address) { f.address } else { f.blocks[0].start };
        work.push((start, 0));
        for &e in extra {
            work.push((e, x.entry_depth.get(&e).copied().unwrap_or(0)));
        }
        let mut jt: Vec<u32> = self.jump_targets.iter().copied().filter(|a| self.labels.contains(a)).collect();
        jt.sort_unstable();
        while let Some((s, d0)) = work.pop() {
            if let Some(&d) = depth.get(&s) {
                if d != d0 {
                    return Err(Unsupported);
                }
                continue;
            }
            depth.insert(s, d0);
            let k = *idx.get(&s).ok_or(Unsupported)?;
            let mut d = d0;
            let mut falls = true;
            for i in &f.blocks[k].instructions {
                let m = i.mnemonic.as_str();
                if m == "call" {
                    d += x.call_delta.get(&i.address).copied().unwrap_or(0);
                } else if let Some(v) = x87_delta(i) {
                    d += v;
                }
                if !(-8..=8).contains(&d) {
                    return Err(Unsupported);
                }
                let target = i.branch_target().filter(|t| self.labels.contains(t));
                if m == "jmp" {
                    match target {
                        Some(t) => work.push((t, d)),
                        None if i.branch_target().is_none() => {
                            for &a in &jt {
                                work.push((a, d));
                            }
                        }
                        None => {}
                    }
                    falls = false;
                    break;
                }
                if m == "ret" || m == "retn" || m == "int3" {
                    falls = false;
                    break;
                }
                if m.starts_with('j') || m.starts_with("loop") {
                    if let Some(t) = target {
                        work.push((t, d));
                    }
                }
            }
            if falls {
                if let Some(nb) = f.blocks.get(k + 1) {
                    work.push((nb.start, d));
                }
            }
        }
        Ok(depth)
    }

    // ---- the window
    fn slot(&self, i: i32) -> R<usize> {
        let x = self.x.as_ref().ok_or(Unsupported)?;
        let j = NFS_LWB - x.depth + i;
        if (0..24).contains(&j) {
            Ok(j as usize)
        } else {
            Err(Unsupported)
        }
    }
    fn st(&mut self, i: i32) -> R<Value> {
        let j = self.slot(i)?;
        let v = self.x.as_ref().unwrap().lw[j];
        Ok(self.b.use_var(v))
    }
    fn set_st(&mut self, i: i32, v: Value) -> R<()> {
        let j = self.slot(i)?;
        let var = self.x.as_ref().unwrap().lw[j];
        self.b.def_var(var, v);
        Ok(())
    }
    fn sti(&mut self, i: i32) -> R<Value> {
        let j = self.slot(i)?;
        let v = self.x.as_ref().unwrap().lwi[j];
        Ok(self.b.use_var(v))
    }
    fn set_sti(&mut self, i: i32, v: Value) -> R<()> {
        let j = self.slot(i)?;
        let var = self.x.as_ref().unwrap().lwi[j];
        self.b.def_var(var, v);
        Ok(())
    }
    fn top_add(&mut self, n: i64) {
        let t = self.x.as_ref().unwrap().top;
        let v = self.b.use_var(t);
        let v = self.b.ins().iadd_imm(v, n);
        self.b.def_var(t, v);
    }
    /// lw fp_push: --l_fp_sp; l_lw[l_fp_sp] = v; l_lwi[l_fp_sp] = 0; ++l_fp_top
    fn fp_push(&mut self, v: Value) -> R<()> {
        self.x.as_mut().unwrap().depth += 1;
        self.set_st(0, v)?;
        let z = self.b.ins().iconst(I64, 0);
        self.set_sti(0, z)?;
        self.top_add(1);
        Ok(())
    }
    /// lw fp_pop: v = l_lw[l_fp_sp]; ++l_fp_sp; --l_fp_top
    fn fp_pop(&mut self) -> R<Value> {
        let v = self.st(0)?;
        self.x.as_mut().unwrap().depth -= 1;
        self.top_add(-1);
        Ok(v)
    }
    /// &g_cpu.st_win[index] (or st_i64_win)
    fn win(&mut self, index: Value, i64win: bool) -> Value {
        let w = self.b.ins().sextend(I64, index);
        let w = self.b.ins().imul_imm(w, 8);
        let a = self.b.ins().iadd(self.cpu, w);
        self.b.ins().iadd_imm(a, if i64win { OFF_ST_I64 } else { OFF_ST_WIN } as i64)
    }
    /// NFS_REGS_OUT_INT's x87 part: g_cpu.fp_top = l_fp_top, g_cpu.fpu_cw = l_fpu_cw
    fn x87_int_out(&mut self) {
        let (top, cw) = { let x = self.x.as_ref().unwrap(); (x.top, x.cw) };
        let t = self.b.use_var(top);
        self.cpu_store(t, OFF_FP_TOP);
        let c = self.b.use_var(cw);
        let c16 = self.b.ins().ireduce(I16, c);
        self.b.ins().store(self.mf, c16, self.cpu, OFF_FPU_CW);
    }
    fn x87_int_in(&mut self) {
        let (top, cw) = { let x = self.x.as_ref().unwrap(); (x.top, x.cw) };
        let t = self.cpu_load(OFF_FP_TOP);
        self.b.def_var(top, t);
        let c = self.b.ins().load(I16, self.mf, self.cpu, OFF_FPU_CW);
        let c = self.b.ins().uextend(I32, c);
        self.b.def_var(cw, c);
    }
    /// NFS_LW_OUT at the current depth
    fn lw_out(&mut self) {
        let (g0, d, lwk, lw, lwi, lws, lwis) = {
            let x = self.x.as_ref().unwrap();
            (x.g0, x.depth, x.lwk, x.lw, x.lwi, x.lws, x.lwis)
        };
        let g = self.b.use_var(g0);
        let sp = self.b.ins().iadd_imm(g, -(d as i64));
        // own entries: l_stw[_sp + j] = l_lw[NFS_LWB - d + j]
        for j in 0..d.max(0) {
            let k = (NFS_LWB - d + j) as usize;
            let idx = self.b.ins().iadd_imm(sp, j as i64);
            let a = self.win(idx, false);
            let v = self.b.use_var(lw[k]);
            self.b.ins().store(self.mf, v, a, 0);
            let a = self.win(idx, true);
            let v = self.b.use_var(lwi[k]);
            self.b.ins().store(self.mf, v, a, 0);
        }
        // caller entries, written only where they changed since the snapshot
        for k in 0..lwk {
            if NFS_LWB + k < NFS_LWB - d {
                continue;
            }
            let s = (NFS_LWB + k) as usize;
            let cur = self.b.use_var(lw[s]);
            let snap = self.b.use_var(lws[k as usize]);
            let cb = self.b.ins().bitcast(I64, MemFlagsData::new(), cur);
            let sb = self.b.ins().bitcast(I64, MemFlagsData::new(), snap);
            let c1 = self.b.ins().icmp(IntCC::NotEqual, cb, sb);
            let curi = self.b.use_var(lwi[s]);
            let snapi = self.b.use_var(lwis[k as usize]);
            let c2 = self.b.ins().icmp(IntCC::NotEqual, curi, snapi);
            let ch = self.b.ins().bor(c1, c2);
            let wr = self.b.create_block();
            let next = self.b.create_block();
            self.b.ins().brif(ch, wr, &[], next, &[]);
            self.b.switch_to_block(wr);
            let idx = self.b.ins().iadd_imm(g, k as i64);
            let a = self.win(idx, false);
            self.b.ins().store(self.mf, cur, a, 0);
            self.b.def_var(lws[k as usize], cur);
            let a = self.win(idx, true);
            self.b.ins().store(self.mf, curi, a, 0);
            self.b.def_var(lwis[k as usize], curi);
            self.b.ins().jump(next, &[]);
            self.b.switch_to_block(next);
        }
        self.cpu_store(sp, OFF_FP_SP);
        // if (_sp <= 8 || _sp > RECOMP_X87_SLOTS - 9) { fp_window_recentre(); l_g0 += g_cpu.fp_sp - _sp; }
        let lo = self.b.ins().icmp_imm(IntCC::SignedLessThanOrEqual, sp, 8);
        let hi = self.b.ins().icmp_imm(IntCC::SignedGreaterThan, sp, RECOMP_X87_SLOTS - 9);
        let rare = self.b.ins().bor(lo, hi);
        let rb = self.b.create_block();
        let next = self.b.create_block();
        self.b.ins().brif(rare, rb, &[], next, &[]);
        self.b.switch_to_block(rb);
        self.call_helper("clif_rt_recentre", &[], &[], &[]);
        let nsp = self.cpu_load(OFF_FP_SP);
        let diff = self.b.ins().isub(nsp, sp);
        let g2 = self.b.ins().iadd(g, diff);
        self.b.def_var(g0, g2);
        self.b.ins().jump(next, &[]);
        self.b.switch_to_block(next);
    }
    /// NFS_LW_IN at the depth the call left (the pending delta applied first)
    fn lw_in(&mut self) {
        let (g0, lw, lwi) = {
            let x = self.x.as_mut().unwrap();
            x.depth += x.pending;
            x.pending = 0;
            (x.g0, x.lw, x.lwi)
        };
        let d = self.x.as_ref().unwrap().depth;
        // l_g0 = g_cpu.fp_sp - (l_fp_sp - NFS_LWB) = fp_sp + d
        let sp = self.cpu_load(OFF_FP_SP);
        let g = self.b.ins().iadd_imm(sp, d as i64);
        self.b.def_var(g0, g);
        for j in 0..d.max(0) {
            let k = (NFS_LWB - d + j) as usize;
            let idx = self.b.ins().iadd_imm(g, (j - d) as i64);
            let a = self.win(idx, false);
            let v = self.b.ins().load(F64, self.mf, a, 0);
            self.b.def_var(lw[k], v);
            let a = self.win(idx, true);
            let v = self.b.ins().load(I64, self.mf, a, 0);
            self.b.def_var(lwi[k], v);
        }
    }
    /// l_lwdelta = NFS_FPD_func (or the annotated guess), read back by the RECOMP_REGS_IN that follows
    fn x87_call_delta(&mut self) {
        let a = self.cur_addr;
        if let Some(x) = self.x.as_mut() {
            x.pending = x.call_delta.get(&a).copied().unwrap_or(0);
        }
    }
    /// RECOMP_ENTER for a function in the scheme (after RECOMP_REGS_LOCALS)
    fn x87_enter(&mut self) {
        let (g0, top, cw, cmp, lwk, lw, lwi, lws, lwis) = {
            let x = self.x.as_ref().unwrap();
            (x.g0, x.top, x.cw, x.cmp, x.lwk, x.lw, x.lwi, x.lws, x.lwis)
        };
        let sp = self.cpu_load(OFF_FP_SP);
        self.b.def_var(g0, sp);
        let t = self.cpu_load(OFF_FP_TOP);
        self.b.def_var(top, t);
        let c = self.b.ins().load(I16, self.mf, self.cpu, OFF_FPU_CW);
        let c = self.b.ins().uextend(I32, c);
        self.b.def_var(cw, c);
        let z = self.c32(0);
        self.b.def_var(cmp, z);
        for k in 0..lwk {
            let idx = self.b.ins().iadd_imm(sp, k as i64);
            let a = self.win(idx, false);
            let v = self.b.ins().load(F64, self.mf, a, 0);
            self.b.def_var(lw[(NFS_LWB + k) as usize], v);
            self.b.def_var(lws[k as usize], v);
            let a = self.win(idx, true);
            let v = self.b.ins().load(I64, self.mf, a, 0);
            self.b.def_var(lwi[(NFS_LWB + k) as usize], v);
            self.b.def_var(lwis[k as usize], v);
        }
        self.x.as_mut().unwrap().depth = 0;
    }
    /// NFS_LW_ENTRY_AT(D): a group entry the body reaches with D values of its own
    fn x87_entry_at(&mut self, dd: i32) {
        let (g0, lwk, lw, lwi, lws, lwis) = {
            let x = self.x.as_ref().unwrap();
            (x.g0, x.lwk, x.lw, x.lwi, x.lws, x.lwis)
        };
        let top = self.b.use_var(g0);
        let g = self.b.ins().iadd_imm(top, dd as i64);
        self.b.def_var(g0, g);
        for k in 0..dd.max(0) {
            let idx = self.b.ins().iadd_imm(top, k as i64);
            let a = self.win(idx, false);
            let v = self.b.ins().load(F64, self.mf, a, 0);
            self.b.def_var(lw[(NFS_LWB - dd + k) as usize], v);
            let a = self.win(idx, true);
            let v = self.b.ins().load(I64, self.mf, a, 0);
            self.b.def_var(lwi[(NFS_LWB - dd + k) as usize], v);
        }
        for k in 0..lwk {
            let idx = self.b.ins().iadd_imm(g, k as i64);
            let a = self.win(idx, false);
            let v = self.b.ins().load(F64, self.mf, a, 0);
            self.b.def_var(lw[(NFS_LWB + k) as usize], v);
            self.b.def_var(lws[k as usize], v);
            let a = self.win(idx, true);
            let v = self.b.ins().load(I64, self.mf, a, 0);
            self.b.def_var(lwi[(NFS_LWB + k) as usize], v);
            self.b.def_var(lwis[k as usize], v);
        }
    }
}

impl<'a, 'e> Tr<'a, 'e> {
    /// lift.rs fmt_fpu_src: the second operand of an x87 arithmetic op, as a double
    fn fpu_src(&mut self, o: &[Op]) -> R<Value> {
        if o.is_empty() {
            return self.st(1);
        }
        let op = if o.len() == 1 { &o[0] } else { &o[1] };
        if op.kind == OP_MEM {
            let a = self.addr(op)?;
            let h = self.host(a);
            return Ok(match op.size {
                4 => {
                    let f = self.b.ins().load(F32, self.mf, h, 0);
                    self.b.ins().fpromote(F64, f)
                }
                8 => self.b.ins().load(F64, self.mf, h, 0),
                _ => {
                    // (double)MEM32(addr): an unsigned 32-bit load
                    let v = self.b.ins().load(I32, self.mf, h, 0);
                    self.b.ins().fcvt_from_uint(F64, v)
                }
            });
        }
        if op.kind == OP_REG {
            return self.st(op.reg as i32 - crate::lift::R_ST0 as i32);
        }
        self.st(1)
    }
    /// lift.rs fpu_dst: st(i) of a two-operand form, else st(0)
    fn fpu_dst(o: &[Op]) -> i32 {
        if o.len() >= 2 && o[0].kind == OP_REG {
            o[0].reg as i32 - crate::lift::R_ST0 as i32
        } else {
            0
        }
    }
    /// lift.rs fpu_popdst: the destination of a popping op, as an index after the pop
    fn fpu_popdst(o: &[Op]) -> i32 {
        let mut i = 1;
        if let Some(x) = o.first() {
            if x.kind == OP_REG && (crate::lift::R_ST0..=crate::lift::R_ST0 + 7).contains(&x.reg) {
                i = (x.reg - crate::lift::R_ST0) as i32;
            }
        }
        if i != 0 {
            i - 1
        } else {
            0
        }
    }
    /// FPU_CMP(x, y): -1 less, 1 greater, 0 equal, 2 unordered
    fn fpu_cmp(&mut self, x: Value, y: Value) -> Value {
        use cranelift_codegen::ir::condcodes::FloatCC;
        let lt = self.b.ins().fcmp(FloatCC::LessThan, x, y);
        let gt = self.b.ins().fcmp(FloatCC::GreaterThan, x, y);
        let eq = self.b.ins().fcmp(FloatCC::Equal, x, y);
        let (m1, p1, z, two) = (self.c32(-1), self.c32(1), self.c32(0), self.c32(2));
        let r = self.b.ins().select(eq, z, two);
        let r = self.b.ins().select(gt, p1, r);
        self.b.ins().select(lt, m1, r)
    }
    /// fp_round_cw(v, cw): by the control word's RC field
    fn round_cw(&mut self, v: Value) -> Value {
        let cw = { let x = self.x.as_ref().unwrap(); x.cw };
        let c = self.b.use_var(cw);
        let rc = self.b.ins().ushr_imm(c, 10);
        let rc = self.b.ins().band_imm(rc, 3);
        let n = self.b.ins().nearest(v);
        let fl = self.b.ins().floor(v);
        let ce = self.b.ins().ceil(v);
        let tr = self.b.ins().trunc(v);
        let is0 = self.b.ins().icmp_imm(IntCC::Equal, rc, 0);
        let is1 = self.b.ins().icmp_imm(IntCC::Equal, rc, 1);
        let is2 = self.b.ins().icmp_imm(IntCC::Equal, rc, 2);
        let r = self.b.ins().select(is2, ce, tr);
        let r = self.b.ins().select(is1, fl, r);
        self.b.ins().select(is0, n, r)
    }
    fn libm1(&mut self, name: &str, x: Value) -> Value {
        self.call_helper(name, &[F64], &[F64], &[x]).unwrap()
    }
    fn libm2(&mut self, name: &str, x: Value, y: Value) -> Value {
        self.call_helper(name, &[F64, F64], &[F64], &[x, y]).unwrap()
    }
    fn set_cmp(&mut self, v: Value) {
        let c = self.x.as_ref().unwrap().cmp;
        self.b.def_var(c, v);
    }
    /// _flag_a = (uint32_t)_fpu_cmp; _flag_b = 0; (the "fcom" flag state)
    fn fcom_flags(&mut self, cmp: Value) {
        self.def(self.fa, cmp);
        let z = self.c32(0);
        self.def(self.fb, z);
        self.flag_state = Some("fcom");
        self.captured = true;
    }
    /// SW: the status word fnstsw stores
    fn status_word(&mut self) -> Value {
        let (cmp, top) = { let x = self.x.as_ref().unwrap(); (x.cmp, x.top) };
        let c = self.b.use_var(cmp);
        let big = self.b.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, c, 0x10000);
        let masked = self.b.ins().band_imm(c, 0x4700);
        let is2 = self.b.ins().icmp_imm(IntCC::Equal, c, 2);
        let neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, c, 0);
        let zero = self.b.ins().icmp_imm(IntCC::Equal, c, 0);
        let (v4500, v0100, v4000, v0) = (self.c32(0x4500), self.c32(0x0100), self.c32(0x4000), self.c32(0));
        let r = self.b.ins().select(zero, v4000, v0);
        let r = self.b.ins().select(neg, v0100, r);
        let r = self.b.ins().select(is2, v4500, r);
        let r = self.b.ins().select(big, masked, r);
        let t = self.b.use_var(top);
        let nt = self.b.ins().ineg(t);
        let nt = self.b.ins().band_imm(nt, 7);
        let nt = self.b.ins().ishl_imm(nt, 11);
        self.b.ins().bor(r, nt)
    }

    /// lift.rs lift_fpu_misc (and fcomi/sahf) for a function in the local window scheme
    fn x87_insn(&mut self, i: &Ins) -> R<()> {
        use cranelift_codegen::ir::condcodes::FloatCC;
        let m = i.mnemonic.as_str();
        let o = &i.ops[..];
        let sti = |x: &Op| x.reg as i32 - crate::lift::R_ST0 as i32;
        let mem0 = o.first().map_or(false, |x| x.kind == OP_MEM);
        match m {
            "fld" if !o.is_empty() => {
                let v = if mem0 {
                    let a = self.addr(&o[0])?;
                    let h = self.host(a);
                    match o[0].size {
                        4 => {
                            let f = self.b.ins().load(F32, self.mf, h, 0);
                            self.b.ins().fpromote(F64, f)
                        }
                        8 => self.b.ins().load(F64, self.mf, h, 0),
                        _ => self.call_helper("clif_rt_ld80", &[I64], &[F64], &[h]).unwrap(),
                    }
                } else {
                    self.st(sti(&o[0]))?
                };
                self.fp_push(v)?;
            }
            "fild" if mem0 => {
                let a = self.addr(&o[0])?;
                let h = self.host(a);
                match o[0].size {
                    2 => {
                        let v = self.b.ins().load(I16, self.mf, h, 0);
                        let v = self.b.ins().sextend(I32, v);
                        let f = self.b.ins().fcvt_from_sint(F64, v);
                        self.fp_push(f)?;
                    }
                    4 => {
                        let v = self.b.ins().load(I32, self.mf, h, 0);
                        let f = self.b.ins().fcvt_from_sint(F64, v);
                        self.fp_push(f)?;
                    }
                    _ => {
                        // fp_push_i64: fp_push((double)_pv); g_st_i64[0] = _pv
                        let v = self.b.ins().load(I64, self.mf, h, 0);
                        let f = self.b.ins().fcvt_from_sint(F64, v);
                        self.fp_push(f)?;
                        self.set_sti(0, v)?;
                    }
                }
            }
            "fstp" if !o.is_empty() => {
                if mem0 {
                    let a = self.addr(&o[0])?;
                    let h = self.host(a);
                    match o[0].size {
                        4 => {
                            let v = self.fp_pop()?;
                            let f = self.b.ins().fdemote(F32, v);
                            self.b.ins().store(self.mf, f, h, 0);
                        }
                        8 => {
                            let v = self.fp_pop()?;
                            self.b.ins().store(self.mf, v, h, 0);
                        }
                        _ => {
                            let v = self.fp_pop()?;
                            self.call_helper("clif_rt_st80", &[I64, F64], &[], &[h, v]);
                        }
                    }
                } else {
                    // { _st[i] = _st[0]; g_st_i64[i] = g_st_i64[0]; fp_pop(); }
                    let k = sti(&o[0]);
                    let v = self.st(0)?;
                    let vi = self.sti(0)?;
                    self.set_st(k, v)?;
                    self.set_sti(k, vi)?;
                    self.fp_pop()?;
                }
            }
            "fst" => {
                if mem0 {
                    let a = self.addr(&o[0])?;
                    let h = self.host(a);
                    let v = self.st(0)?;
                    match o[0].size {
                        4 => {
                            let f = self.b.ins().fdemote(F32, v);
                            self.b.ins().store(self.mf, f, h, 0);
                        }
                        8 => {
                            self.b.ins().store(self.mf, v, h, 0);
                        }
                        _ => {}
                    }
                }
                // fst st(i): lift.rs writes nothing
            }
            "fistp" | "fist" if mem0 => {
                let a = self.addr(&o[0])?;
                let h = self.host(a);
                match o[0].size {
                    2 | 4 => {
                        let v = if m == "fistp" { self.fp_pop()? } else { self.st(0)? };
                        let r = self.round_cw(v);
                        let n = self.b.ins().fcvt_to_sint_sat(I32, r);
                        if o[0].size == 2 {
                            let n16 = self.b.ins().ireduce(I16, n);
                            self.b.ins().store(self.mf, n16, h, 0);
                        } else {
                            self.b.ins().store(self.mf, n, h, 0);
                        }
                    }
                    _ => {
                        // fp_st0_to_i64(_st[0], g_st_i64[0], _fpu_cw): the shadow while st0 still equals it
                        let v0 = self.st(0)?;
                        let sh = self.sti(0)?;
                        let shf = self.b.ins().fcvt_from_sint(F64, sh);
                        let same = self.b.ins().fcmp(FloatCC::Equal, v0, shf);
                        let r = self.round_cw(v0);
                        let n = self.b.ins().fcvt_to_sint_sat(I64, r);
                        let q = self.b.ins().select(same, sh, n);
                        if m == "fistp" {
                            self.fp_pop()?;
                        }
                        self.b.ins().store(self.mf, q, h, 0);
                    }
                }
            }
            "fadd" | "fsub" | "fmul" | "fdiv" | "fsubr" | "fdivr" => {
                if o.is_empty() && (m == "fsubr" || m == "fdivr") {
                    return Ok(()); // lift.rs writes nothing for the operandless reverse forms
                }
                let (d, src) = if o.is_empty() { (0, self.st(1)?) } else { (Self::fpu_dst(o), self.fpu_src(o)?) };
                let dv = self.st(d)?;
                let r = match m {
                    "fadd" => self.b.ins().fadd(dv, src),
                    "fsub" => self.b.ins().fsub(dv, src),
                    "fmul" => self.b.ins().fmul(dv, src),
                    "fdiv" => self.b.ins().fdiv(dv, src),
                    "fsubr" => self.b.ins().fsub(src, dv),
                    _ => self.b.ins().fdiv(src, dv),
                };
                self.set_st(d, r)?;
            }
            "faddp" | "fsubp" | "fmulp" | "fdivp" | "fsubrp" | "fdivrp" => {
                let v = self.fp_pop()?;
                let d = Self::fpu_popdst(o);
                let dv = self.st(d)?;
                let zero = self.b.ins().f64const(0.0);
                let r = match m {
                    "faddp" => self.b.ins().fadd(dv, v),
                    "fsubp" => self.b.ins().fsub(dv, v),
                    "fmulp" => self.b.ins().fmul(dv, v),
                    "fsubrp" => self.b.ins().fsub(v, dv),
                    "fdivp" => {
                        // d = _v == 0.0 ? d : d / _v
                        let q = self.b.ins().fdiv(dv, v);
                        let z = self.b.ins().fcmp(FloatCC::Equal, v, zero);
                        self.b.ins().select(z, dv, q)
                    }
                    _ => {
                        // d = d == 0.0 ? _v : _v / d
                        let q = self.b.ins().fdiv(v, dv);
                        let z = self.b.ins().fcmp(FloatCC::Equal, dv, zero);
                        self.b.ins().select(z, v, q)
                    }
                };
                self.set_st(d, r)?;
            }
            "fchs" | "fabs" | "fsqrt" => {
                let v = self.st(0)?;
                let r = match m {
                    "fchs" => self.b.ins().fneg(v),
                    "fabs" => self.b.ins().fabs(v),
                    _ => self.b.ins().sqrt(v),
                };
                self.set_st(0, r)?;
            }
            "fimul" | "fiadd" | "fisub" | "fisubr" | "fidiv" | "fidivr" if mem0 => {
                let a = self.addr(&o[0])?;
                let h = self.host(a);
                let src = if o[0].size == 2 {
                    let v = self.b.ins().load(I16, self.mf, h, 0);
                    let v = self.b.ins().sextend(I32, v);
                    self.b.ins().fcvt_from_sint(F64, v)
                } else {
                    let v = self.b.ins().load(I32, self.mf, h, 0);
                    self.b.ins().fcvt_from_sint(F64, v)
                };
                let s0 = self.st(0)?;
                let r = match m {
                    "fimul" => self.b.ins().fmul(s0, src),
                    "fiadd" => self.b.ins().fadd(s0, src),
                    "fisub" => self.b.ins().fsub(s0, src),
                    "fidiv" => self.b.ins().fdiv(s0, src),
                    "fisubr" => self.b.ins().fsub(src, s0),
                    _ => self.b.ins().fdiv(src, s0),
                };
                self.set_st(0, r)?;
            }
            "fxch" => {
                let k = if o.is_empty() { 1 } else { sti(&o[o.len() - 1]) };
                let (a, b) = (self.st(0)?, self.st(k)?);
                let (ai, bi) = (self.sti(0)?, self.sti(k)?);
                self.set_st(0, b)?;
                self.set_st(k, a)?;
                self.set_sti(0, bi)?;
                self.set_sti(k, ai)?;
            }
            "fincstp" => {
                self.fp_pop()?;
            }
            "fdecstp" => {
                let z = self.b.ins().f64const(0.0);
                self.fp_push(z)?;
            }
            "ffree" | "ffreep" | "wait" | "fwait" | "fnclex" | "fclex" => {}
            "fcompp" | "fucompp" => {
                let (a, b) = (self.st(0)?, self.st(1)?);
                let c = self.fpu_cmp(a, b);
                self.set_cmp(c);
                self.fp_pop()?;
                self.fp_pop()?;
                self.fcom_flags(c);
            }
            "fcom" | "fcomp" | "fucom" | "fucomp" => {
                let a = self.st(0)?;
                let b = if o.is_empty() { self.st(1)? } else { self.fpu_src(o)? };
                let c = self.fpu_cmp(a, b);
                self.set_cmp(c);
                if m == "fcomp" || m == "fucomp" {
                    self.fp_pop()?;
                }
                self.fcom_flags(c);
            }
            "ftst" => {
                let a = self.st(0)?;
                let z = self.b.ins().f64const(0.0);
                let c = self.fpu_cmp(a, z);
                self.set_cmp(c);
                // lift.rs: the "fcom" state without writing _flag_a
                self.flag_state = Some("fcom");
                self.captured = true;
            }
            "fcomi" | "fucomi" | "fcompi" | "fucompi" | "fcomip" | "fucomip" => {
                // _flag_a = SSE_COMI(_st[0], src); _flag_b = 0; _cf = _flag_a & 1u;
                let a = self.st(0)?;
                let b = self.fpu_src(o)?;
                let lt = self.b.ins().fcmp(FloatCC::LessThan, a, b);
                let gt = self.b.ins().fcmp(FloatCC::GreaterThan, a, b);
                let eq = self.b.ins().fcmp(FloatCC::Equal, a, b);
                let (v1, v0, v40, v45) = (self.c32(1), self.c32(0), self.c32(0x40), self.c32(0x45));
                let r = self.b.ins().select(eq, v40, v45);
                let r = self.b.ins().select(gt, v0, r);
                let r = self.b.ins().select(lt, v1, r);
                self.def(self.fa, r);
                let z = self.c32(0);
                self.def(self.fb, z);
                let c = self.b.ins().band_imm(r, 1);
                self.def(self.cf, c);
                if matches!(m, "fcompi" | "fucompi" | "fcomip" | "fucomip") {
                    self.fp_pop()?;
                }
                self.flag_state = Some("eflags");
                self.captured = true;
            }
            "sahf" => {
                // _flag_a = (eax >> 8) & 0xD5u; _flag_b = 0; _cf = _flag_a & 1u; _flag_k = FK_EFLAGS
                let e = self.get(EAX);
                let s = self.b.ins().ushr_imm(e, 8);
                let fa = self.b.ins().band_imm(s, 0xD5);
                self.def(self.fa, fa);
                let z = self.c32(0);
                self.def(self.fb, z);
                let c = self.b.ins().band_imm(fa, 1);
                self.def(self.cf, c);
                let k = self.c32(FK_EFLAGS);
                self.def(self.fk, k);
                self.flag_state = Some("eflags");
                self.captured = true;
            }
            _ if m.starts_with("fcmov") => {
                let j = match m {
                    "fcmovb" => "jb",
                    "fcmovnb" => "jae",
                    "fcmove" => "je",
                    "fcmovne" => "jne",
                    "fcmovbe" => "jbe",
                    "fcmovnbe" => "ja",
                    "fcmovu" => "jp",
                    "fcmovnu" => "jnp",
                    _ => return Err(Unsupported),
                };
                let k = if o.is_empty() { 1 } else { sti(&o[o.len() - 1]) };
                let c = self.condition(j)?;
                let (a, b) = (self.st(0)?, self.st(k)?);
                let r = self.b.ins().select(c, b, a);
                self.set_st(0, r)?;
            }
            "fnstsw" | "fstsw" => {
                let sw = self.status_word();
                if mem0 {
                    let a = self.addr(&o[0])?;
                    self.mem_store(a, 2, sw);
                } else {
                    let e = self.get(EAX);
                    let hi = self.b.ins().band_imm(e, 0xFFFF_0000);
                    let r = self.b.ins().bor(hi, sw);
                    self.set(EAX, r);
                }
            }
            "fnstcw" | "fstcw" if mem0 => {
                let cw = self.x.as_ref().unwrap().cw;
                let c = self.b.use_var(cw);
                let a = self.addr(&o[0])?;
                self.mem_store(a, 2, c);
            }
            "fldcw" if mem0 => {
                let a = self.addr(&o[0])?;
                let v = self.mem_load(a, 2);
                let cw = self.x.as_ref().unwrap().cw;
                self.b.def_var(cw, v);
            }
            "fxam" => {
                // _c = isnan ? 0x0100 : isinf ? 0x0500 : == 0 ? 0x4000 : |v| < DBL_MIN ? 0x4400 : 0x0400; sign: |= 0x0200
                let v = self.st(0)?;
                let av = self.b.ins().fabs(v);
                let nan = self.b.ins().fcmp(FloatCC::Unordered, v, v);
                let inf = self.b.ins().f64const(f64::INFINITY);
                let isinf = self.b.ins().fcmp(FloatCC::Equal, av, inf);
                let z = self.b.ins().f64const(0.0);
                let iszero = self.b.ins().fcmp(FloatCC::Equal, v, z);
                let dmin = self.b.ins().f64const(2.2250738585072014e-308);
                let sub = self.b.ins().fcmp(FloatCC::LessThan, av, dmin);
                let (c100, c500, c4000, c4400, c400) = (self.c32(0x100), self.c32(0x500), self.c32(0x4000), self.c32(0x4400), self.c32(0x400));
                let r = self.b.ins().select(sub, c4400, c400);
                let r = self.b.ins().select(iszero, c4000, r);
                let r = self.b.ins().select(isinf, c500, r);
                let r = self.b.ins().select(nan, c100, r);
                let bits = self.b.ins().bitcast(I64, MemFlagsData::new(), v);
                let sgn = self.b.ins().ushr_imm(bits, 63);
                let sgn = self.b.ins().ireduce(I32, sgn);
                let sgn = self.b.ins().ishl_imm(sgn, 9);
                let r = self.b.ins().bor(r, sgn);
                let r = self.b.ins().bor_imm(r, 0x10000);
                self.set_cmp(r);
            }
            "fld1" | "fldz" | "fldpi" | "fldl2e" | "fldl2t" | "fldln2" | "fldlg2" => {
                let c = match m {
                    "fld1" => 1.0,
                    "fldz" => 0.0,
                    "fldpi" => 3.14159265358979323846,
                    "fldl2e" => 1.4426950408889634,
                    "fldl2t" => 3.321928094887362,
                    "fldln2" => 0.6931471805599453,
                    _ => 0.30102999566398120,
                };
                let v = self.b.ins().f64const(c);
                self.fp_push(v)?;
            }
            "fyl2x" | "fyl2xp1" => {
                let x = self.fp_pop()?;
                let x = if m == "fyl2xp1" {
                    let one = self.b.ins().f64const(1.0);
                    self.b.ins().fadd(x, one)
                } else {
                    x
                };
                let l = self.libm1("log", x);
                let ln2 = self.b.ins().f64const(0.6931471805599453);
                let q = self.b.ins().fdiv(l, ln2);
                let s0 = self.st(0)?;
                let r = self.b.ins().fmul(s0, q);
                self.set_st(0, r)?;
            }
            "f2xm1" => {
                let two = self.b.ins().f64const(2.0);
                let s0 = self.st(0)?;
                let p = self.libm2("pow", two, s0);
                let one = self.b.ins().f64const(1.0);
                let r = self.b.ins().fsub(p, one);
                self.set_st(0, r)?;
            }
            "fptan" => {
                let s0 = self.st(0)?;
                let t = self.libm1("tan", s0);
                self.set_st(0, t)?;
                let one = self.b.ins().f64const(1.0);
                self.fp_push(one)?;
                let c = self.c32(1);
                self.set_cmp(c);
            }
            "fpatan" => {
                let x = self.fp_pop()?;
                let s0 = self.st(0)?;
                let r = self.libm2("atan2", s0, x);
                self.set_st(0, r)?;
            }
            "fprem" | "fprem1" => {
                let (a, b) = (self.st(0)?, self.st(1)?);
                let r = self.libm2("fmod", a, b);
                self.set_st(0, r)?;
                let c = self.c32(1);
                self.set_cmp(c);
            }
            "fscale" => {
                // _st[0] *= pow(2.0, (double)(int)_st[1])
                let s1 = self.st(1)?;
                let n = self.b.ins().fcvt_to_sint_sat(I32, s1);
                let nf = self.b.ins().fcvt_from_sint(F64, n);
                let two = self.b.ins().f64const(2.0);
                let p = self.libm2("pow", two, nf);
                let s0 = self.st(0)?;
                let r = self.b.ins().fmul(s0, p);
                self.set_st(0, r)?;
            }
            "fsin" | "fcos" => {
                let s0 = self.st(0)?;
                let r = self.libm1(if m == "fsin" { "sin" } else { "cos" }, s0);
                self.set_st(0, r)?;
                let c = self.c32(1);
                self.set_cmp(c);
            }
            "fsincos" => {
                let a = self.st(0)?;
                let c = self.libm1("cos", a);
                self.set_st(0, c)?;
                let s = self.libm1("sin", a);
                self.fp_push(s)?;
                let one = self.c32(1);
                self.set_cmp(one);
            }
            "frndint" => {
                let s0 = self.st(0)?;
                let r = self.round_cw(s0);
                self.set_st(0, r)?;
            }
            // the forms lift.rs writes nothing for (no operand, or not a memory operand)
            "fld" | "fstp" | "fild" | "fistp" | "fist" | "fimul" | "fiadd" | "fisub" | "fisubr" | "fidiv" | "fidivr" | "fnstcw"
            | "fstcw" | "fldcw" => {}
            _ => return Err(Unsupported),
        }
        Ok(())
    }
}

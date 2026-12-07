//! The whole lift, as work/tools/e2e.ps1 runs it with the Python tools, in one process:
//! exe seeds and catalog passes, sled and rescue, exe lift; d3dx prepare, catalog passes, reachable
//! filter, d3dx lift; lw; the exe profile and text-table headers. Catalogs stay in memory between
//! stages (with --keep, every intermediate file is written too, under <work>).

use crate::catalog::{Catalog, Head};
use crate::disasm::Disassembler;
use crate::fx::FxSet;
use crate::pe::Pe;
use crate::{liftcmd, lw, stages, tables};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Instant;

pub struct Opts {
    pub exe: String,
    pub dll: String,
    pub work: String,
    pub gen: String,
    pub headers: String,
    pub config: String,
    pub keep: bool,
    /// close a generated file at this many bytes of C (0: run_lift.py's grouping, 400 functions a file)
    pub split_bytes: usize,
    /// lift each group of functions that share code once (`lift --merge-shared`)
    pub merge_shared: bool,
    /// integer functions through Cranelift (`lift --clif`, feature "clif")
    pub clif: bool,
}

fn stage<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    eprintln!("== {name}");
    let r = f();
    eprintln!("== {name}: {:.1}s", t.elapsed().as_secs_f64());
    r
}

fn discover(pe: &Pe, name: &str, seeds: &BTreeSet<u32>) -> Catalog {
    let mut s = seeds.clone();
    s.insert(pe.image_base + pe.entry_rva);
    let mut dis = Disassembler::new(pe);
    let mut funcs = dis.find_functions(pe.code_start, pe.code_end, &s);
    // run_lift.py: dropped seeds with a prologue, decoded on their own
    let prologues: [&[u8]; 5] = [b"\x55\x8b\xec", b"\x8b\xff\x55", b"\x6a\xff\x68", b"\x83\xec", b"\x81\xec"];
    for va in s.iter().copied().filter(|a| !funcs.contains_key(a)).collect::<Vec<_>>() {
        if !(pe.code_start <= va && va < pe.code_end) || va < pe.image_base {
            continue;
        }
        let o = (va - pe.image_base) as usize;
        let head: &[u8] = if o < pe.data.len() { &pe.data[o..(o + 3).min(pe.data.len())] } else { &[] };
        if !prologues.iter().any(|p| head.starts_with(p)) {
            continue;
        }
        if let Some(f) = dis.disassemble_function(va) {
            if !f.blocks.is_empty() {
                funcs.insert(va, f);
            }
        }
    }
    let mut cat = Catalog::new(Head { exe: name.to_string(), image_base: pe.image_base, code_start: pe.code_start, code_end: pe.code_end });
    for f in funcs.values() {
        cat.add_discovered(f);
    }
    eprintln!("[*] {} functions", cat.funcs.len());
    cat
}

/// merge_seeds.py's count, then catalog + jump-table passes until the count stops changing
fn catalog_passes(pe: &Pe, name: &str, fixed: &[Vec<u32>], work: &str, keep: bool) -> (Catalog, Vec<(u32, String)>) {
    let mut jt: Vec<(u32, String)> = Vec::new();
    let mut previous: i64 = -1;
    let mut cat = Catalog::default();
    for pass in 1..=4 {
        let mut all: BTreeSet<u32> = BTreeSet::new();
        // merge order: vtable, rtti, jumptable, reloc (fixed = [vtable, rtti, reloc] or [reloc])
        let n = fixed.len();
        for s in &fixed[..n - 1] {
            all.extend(s.iter().copied());
        }
        all.extend(jt.iter().map(|x| x.0));
        all.extend(fixed[n - 1].iter().copied());
        let count = all.len() as i64;
        eprintln!("[*] {name} pass {pass}: {count} seeds");
        if count == previous {
            break;
        }
        previous = count;
        cat = stage(&format!("{name} catalog {pass}"), || discover(pe, name, &all));
        jt = stage(&format!("{name} jump tables {pass}"), || stages::jump_table_seeds(pe, &cat));
        if keep {
            cat.write(&format!("{work}/{name}.catalog{pass}.json"));
            stages::write_jump_table_seeds(&format!("{work}/{name}.jumptable_seeds{pass}.json"), &jt);
        }
    }
    (cat, jt)
}

pub fn run(o: &Opts) {
    let t0 = Instant::now();
    fs::create_dir_all(&o.work).unwrap();
    fs::create_dir_all(&o.gen).unwrap();
    fs::create_dir_all(&o.headers).unwrap();
    let exe_name = o.exe.rsplit(|c| c == '/' || c == '\\').next().unwrap().to_string();
    // a protected or packed copy is refused before anything is written from it (exit 3)
    let exe_bytes = fs::read(&o.exe).unwrap_or_else(|e| panic!("{}: {e}", o.exe));
    if let Err(e) = crate::pe::check_liftable(&exe_bytes).and_then(|()| crate::pe::check_build(&exe_bytes).map(|_| ())) {
        eprintln!("{}: {e}", o.exe);
        std::process::exit(3);
    }
    let exe = Pe::parse(exe_bytes);

    // ---- the exe
    let (vt, rt, rl) = stage("exe seeds", || (stages::vtable_seeds(&exe), stages::rtti_seeds(&exe), stages::reloc_seeds(&exe)));
    let (mut cat, jt) = catalog_passes(&exe, &exe_name, &[vt, rt, rl], &o.work, o.keep);
    stage("exe sled + rescue", || {
        stages::sled(&exe, &mut cat);
        stages::rescue(&exe, &mut cat, &jt);
    });
    let cat_path = format!("{}/{exe_name}.catalog.json", o.work);
    cat.write(&cat_path);
    drop(cat);
    let none = FxSet::<u32>::default();
    // with --merge-shared the merge rounds re-lift: Cranelift runs once, on the final lift
    let clif_now = o.clif && !o.merge_shared;
    let mut leads = stage("exe lift", || liftcmd::cmd_lift(&o.exe, &cat_path, &o.gen, 400, o.split_bytes, "", &o.config, o.merge_shared, &none, clif_now));

    // ---- d3dx9_30.dll, relocated to 0x00A00000 in an analysis copy
    let dll_name = o.dll.rsplit(|c| c == '/' || c == '\\').next().unwrap().to_string();
    let copy_path = format!("{}/{dll_name}", o.work);
    let seeds = stage("d3dx prepare", || {
        let src = Pe::load(&o.dll);
        let (bytes, seeds) = stages::prepare_module(&src, 0x00A0_0000);
        stages::write_bytes(&copy_path, &bytes);
        seeds
    });
    let dseeds: Vec<u32> = seeds.as_array().unwrap().iter().map(|e| e["address"].as_u64().unwrap() as u32).collect();
    let module = Pe::load(&copy_path);
    let (dcat, djt) = catalog_passes(&module, &dll_name, &[dseeds], &o.work, o.keep);
    let filtered = stage("d3dx reachable filter", || stages::reachable_filter(&exe, &module, &dll_name, &dcat, &djt));
    drop(dcat);
    let fpath = format!("{}/{dll_name}.catalog_filtered.json", o.work);
    filtered.write(&fpath);
    drop(filtered);
    leads.extend(stage("d3dx lift", || liftcmd::cmd_lift(&copy_path, &fpath, &o.gen, 400, o.split_bytes, "d3dx_", &o.config, o.merge_shared, &none, clif_now)));
    let mut no_merge = FxSet::<u32>::default();
    if !leads.is_empty() {
        // A merged body falls out of the local x87 window scheme as a whole when its entries reach a label at
        // different x87 depths, or when one member brings a hook, an unimplemented site or a second return
        // depth. Up to three rounds: the entries named at a depth conflict leave their group (and are lifted
        // alone again); a group still out of the scheme after that, or out for another reason, is unmerged.
        for round in 1..=3 {
            let info: crate::fx::FxMap<u32, lw::Info> = stage("merge check", || lw::analyze_all(&o.gen).into_iter().collect());
            let mut n = 0;
            for a in &leads {
                let r = match info.get(a) {
                    Some(r) if r.fp && !r.lw => r,
                    _ => continue,
                };
                n += 1;
                let named: Vec<u32> = r.merge_at.iter().copied().filter(|&l| l != *a && info.contains_key(&l)).collect();
                if r.why == "merge" && !named.is_empty() && round < 3 {
                    no_merge.extend(named);
                } else {
                    no_merge.insert(*a);
                }
            }
            eprintln!("[*] merge-shared round {round}: {n} of {} groups out of the x87 scheme", leads.len());
            if n == 0 {
                break;
            }
            leads = stage("exe lift (again)", || liftcmd::cmd_lift(&o.exe, &cat_path, &o.gen, 400, o.split_bytes, "", &o.config, true, &no_merge, false));
            leads.extend(stage("d3dx lift (again)", || liftcmd::cmd_lift(&copy_path, &fpath, &o.gen, 400, o.split_bytes, "d3dx_", &o.config, true, &no_merge, false)));
        }
    }

    if o.clif && o.merge_shared {
        stage("exe lift (clif)", || liftcmd::cmd_lift(&o.exe, &cat_path, &o.gen, 400, o.split_bytes, "", &o.config, true, &no_merge, true));
        stage("d3dx lift (clif)", || liftcmd::cmd_lift(&copy_path, &fpath, &o.gen, 400, o.split_bytes, "d3dx_", &o.config, true, &no_merge, true));
    }

    // ---- lw, headers
    let x87 = Path::new(&o.config).join("x87_float.txt").to_string_lossy().into_owned();
    stage("lw", || lw::run(&o.gen, &x87));
    // --clif: the x87 functions in the local window scheme, compiled with what the lw analysis decided
    #[cfg(feature = "clif")]
    if o.clif {
        stage("exe clif x87", || liftcmd::clif_x87_pass(&o.exe, &cat_path, &o.gen, "", &o.config, o.merge_shared, &no_merge));
        stage("d3dx clif x87", || liftcmd::clif_x87_pass(&copy_path, &fpath, &o.gen, "d3dx_", &o.config, o.merge_shared, &no_merge));
    }
    stage("exe profile + text tables", || {
        tables::exe_profile(&exe, &format!("{}/fo2_exe_profile.h", o.headers));
        tables::text_tables(&exe, &o.gen, &format!("{}/fo2_text_tables.h", o.headers));
    });
    let _ = FxSet::<u32>::default();
    eprintln!("== lift done in {:.1}s", t0.elapsed().as_secs_f64());
}

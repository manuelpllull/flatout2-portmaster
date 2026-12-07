//! fo2recomp: the FlatOut 2 lift pipeline in Rust, for building on the handheld itself.
//!
//! Each subcommand replaces one Python stage and writes the same bytes:
//!   fo2recomp catalog <exe> <seeds.json> <catalog.json>      scripts/run_lift.py catalog (pcrecomp disasm32)
//!   fo2recomp lift <exe> <catalog.json> <outdir> [...]       scripts/run_lift.py lift (pcrecomp lift32)

#[cfg(feature = "clif")]
mod clif;
#[cfg(feature = "clif")]
mod clifgen;
mod catalog;
mod cs;
mod disasm;
mod fx;
mod json;
mod lift;
mod liftcmd;
mod lw;
mod ordlookup;
mod pe;
mod pipeline;
mod simd;
mod stages;
mod tables;

use std::collections::BTreeSet;
use std::time::Instant;

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}

fn basename(p: &str) -> &str {
    p.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(p)
}

/// `int(a, 0)` for a string, or the number itself
fn seed_value(v: &serde_json::Value) -> Option<i64> {
    let a = match v {
        serde_json::Value::Object(m) => m.get("address")?,
        other => other,
    };
    match a {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => {
            let s = s.trim();
            if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                i64::from_str_radix(h, 16).ok()
            } else {
                s.parse().ok()
            }
        }
        _ => None,
    }
}

fn cmd_catalog(exe: &str, seeds_path: &str, out: &str) {
    let pe = pe::Pe::load(exe);
    let mut seeds: BTreeSet<u32> = BTreeSet::new();
    seeds.insert(pe.image_base + pe.entry_rva);
    let txt = std::fs::read_to_string(seeds_path).unwrap_or_else(|e| die(&format!("{seeds_path}: {e}")));
    let list: Vec<serde_json::Value> = serde_json::from_str(txt.trim_start_matches('\u{feff}')).unwrap_or_else(|e| die(&format!("{seeds_path}: {e}")));
    for v in &list {
        if let Some(a) = seed_value(v) {
            seeds.insert(a as u32);
        }
    }
    let mut dis = disasm::Disassembler::new(&pe);
    let t = Instant::now();
    let mut funcs = dis.find_functions(pe.code_start, pe.code_end, &seeds);
    eprintln!("[*] {} functions in {:.0}s", funcs.len(), t.elapsed().as_secs_f64());

    // run_lift.py: seeds dropped as "not an instruction boundary" that open with a prologue, decoded alone
    let prologues: [&[u8]; 5] = [b"\x55\x8b\xec", b"\x8b\xff\x55", b"\x6a\xff\x68", b"\x83\xec", b"\x81\xec"];
    let mut rescued = 0;
    let missing: Vec<u32> = seeds.iter().copied().filter(|a| !funcs.contains_key(a)).collect();
    for va in missing {
        if !(pe.code_start <= va && va < pe.code_end) {
            continue;
        }
        // Python indexes the FILE bytes with the RVA here: data[va - image_base:][:3]
        let head: &[u8] = if va >= pe.image_base {
            let o = (va - pe.image_base) as usize;
            if o < pe.data.len() { &pe.data[o..(o + 3).min(pe.data.len())] } else { &[] }
        } else {
            &[]
        };
        if !prologues.iter().any(|p| head.starts_with(p)) {
            continue;
        }
        if let Some(f) = dis.disassemble_function(va) {
            if !f.blocks.is_empty() {
                funcs.insert(va, f);
                rescued += 1;
            }
        }
    }
    if rescued > 0 {
        eprintln!("[*] {rescued} dropped seeds with a function prologue decoded on their own");
    }

    let mut cat = catalog::Catalog::new(catalog::Head {
        exe: basename(exe).to_string(),
        image_base: pe.image_base,
        code_start: pe.code_start,
        code_end: pe.code_end,
    });
    for f in funcs.values() {
        cat.add_discovered(f);
    }
    cat.write(out);
    eprintln!("[*] wrote {out}");
}

/// Peak resident memory (Linux), for the stage logs.
fn report_peak() {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        if let Some(l) = s.lines().find(|l| l.starts_with("VmHWM:")) {
            eprintln!("[*] peak memory {}", l[6..].trim());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let t = Instant::now();
    match args.get(1).map(|s| s.as_str()) {
        Some("catalog") if args.len() == 5 => cmd_catalog(&args[2], &args[3], &args[4]),
        Some("lift") if args.len() >= 5 => {
            let opt = |k: &str| args.iter().position(|a| a == k).map(|i| args[i + 1].clone());
            let split = opt("--split").map(|s| s.parse().unwrap()).unwrap_or(400);
            let split_bytes = opt("--split-bytes").map(|s| s.parse().unwrap()).unwrap_or(0);
            let prefix = opt("--prefix").unwrap_or_default();
            let config = opt("--config").unwrap_or_else(|| "config".into());
            liftcmd::cmd_lift(&args[2], &args[3], &args[4], split, split_bytes, &prefix, &config, args.iter().any(|a| a == "--merge-shared"), &Default::default(), args.iter().any(|a| a == "--clif"));
        }
        Some("seeds") if args.len() == 4 => {
            let pe = pe::Pe::load(&args[2]);
            let d = &args[3];
            let v = stages::vtable_seeds(&pe);
            stages::write_seed_list(&format!("{d}/vtable_seeds.json"), &v, "method from a vtable-shaped run of code pointers", true, Some(1));
            let r = stages::rtti_seeds(&pe);
            stages::write_seed_list(&format!("{d}/rtti_seeds.json"), &r, "virtual method from RTTI vtable", true, Some(1));
            let l = stages::reloc_seeds(&pe);
            stages::write_seed_list(&format!("{d}/reloc_seeds.json"), &l, "relocated code pointer", false, None);
            eprintln!("[*] {} vtable, {} rtti, {} relocated-pointer seeds", v.len(), r.len(), l.len());
        }
        Some("merge") if args.len() == 3 => println!("{}", stages::merge_seeds(&args[2])),
        Some("jt") if args.len() == 5 => {
            let pe = pe::Pe::load(&args[2]);
            let cat = catalog::Catalog::read(&args[3]);
            stages::write_jump_table_seeds(&args[4], &stages::jump_table_seeds(&pe, &cat));
        }
        Some("sled") if args.len() == 4 => {
            let pe = pe::Pe::load(&args[2]);
            let mut cat = catalog::Catalog::read(&args[3]);
            stages::sled(&pe, &mut cat);
            cat.write(&args[3]);
        }
        Some("rescue") if args.len() == 4 => {
            let pe = pe::Pe::load(&args[2]);
            let mut cat = catalog::Catalog::read(&args[3]);
            let jt_path = std::path::Path::new(&args[3]).with_file_name("jumptable_seeds.json");
            let jt = stages::read_jump_table_seeds(&jt_path.to_string_lossy());
            stages::rescue(&pe, &mut cat, &jt);
            cat.write(&args[3]);
        }
        Some("prepare") if args.len() == 6 => {
            let src = pe::Pe::load(&args[2]);
            let base = u32::from_str_radix(args[3].trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap();
            let (bytes, seeds) = stages::prepare_module(&src, base);
            stages::write_bytes(&args[4], &bytes);
            stages::write_value(&args[5], &seeds, Some(1));
        }
        Some("filter") if args.len() == 6 => {
            let exe = pe::Pe::load(&args[2]);
            let module = pe::Pe::load(&args[3]);
            let cat = catalog::Catalog::read(&args[4]);
            let jt_path = std::path::Path::new(&args[4]).with_file_name("jumptable_seeds.json");
            let jt = stages::read_jump_table_seeds(&jt_path.to_string_lossy());
            let out = stages::reachable_filter(&exe, &module, basename(&args[3]), &cat, &jt);
            out.write(&args[5]);
        }
        Some("lw") if args.len() == 4 => lw::run(&args[2], &args[3]),
        #[cfg(feature = "clif")]
        Some("clif-bench") if args.len() >= 4 => clif::bench(
            &args[2],
            &args[3],
            args.get(4).map(|s| s.as_str()).unwrap_or("speed"),
            args.get(5).map(|s| s.as_str()).unwrap_or("backtracking"),
        ),
        Some("exe-profile") if args.len() == 4 => tables::exe_profile(&pe::Pe::load(&args[2]), &args[3]),
        Some("text-tables") if args.len() == 5 => tables::text_tables(&pe::Pe::load(&args[2]), &args[3], &args[4]),
        Some("check-exe") if args.len() == 3 => {
            let d = std::fs::read(&args[2]).unwrap_or_else(|e| die(&format!("{}: {e}", args[2])));
            match pe::check_liftable(&d).and_then(|()| pe::check_build(&d)) {
                Ok(b) => println!("{}: can be lifted ({b})", args[2]),
                Err(e) => { eprintln!("{}: {e}", args[2]); std::process::exit(3) }
            }
        }
        Some("pipeline") => {
            let opt = |k: &str| args.iter().position(|a| a == k).map(|i| args[i + 1].clone());
            let need = |k: &str| opt(k).unwrap_or_else(|| die(&format!("pipeline: {k} is required")));
            pipeline::run(&pipeline::Opts {
                exe: need("--exe"),
                dll: need("--dll"),
                work: need("--work"),
                gen: need("--gen"),
                headers: need("--headers"),
                config: need("--config"),
                keep: args.iter().any(|a| a == "--keep"),
                split_bytes: opt("--split-bytes").map(|s| s.parse().unwrap()).unwrap_or(0),
                merge_shared: args.iter().any(|a| a == "--merge-shared"),
                clif: args.iter().any(|a| a == "--clif"),
            })
        }
        _ => die("usage: fo2recomp catalog <exe> <seeds.json> <catalog.json>
       fo2recomp lift <exe> <catalog.json> <outdir> [--split N] [--split-bytes B] [--prefix P] [--config DIR] [--merge-shared] [--clif]
       fo2recomp check-exe <exe>    (exit 3: not liftable, e.g. a protected copy)
       fo2recomp pipeline --exe E --dll D --work W --gen G --headers H --config C [--keep] [--split-bytes B] [--merge-shared] [--clif]"),
    }
    eprintln!("[*] {:.1}s", t.elapsed().as_secs_f64());
    report_peak();
}

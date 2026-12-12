//! scripts/run_lift.py lift: every catalogued function lifted to C, plus the tables beside it.

use crate::catalog::{CFunc, Catalog};
use crate::cs::Decoder;
use crate::fx::{FxMap, FxSet};
use std::rc::Rc;
use crate::lift::{Ins, LBlock, LFunc, Lifter};
use crate::pe::Pe;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

/// config/<name>: "VA  comment" lines -> {va: comment}, in file order of first appearance
fn va_list(config: &str, name: &str) -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    let p = Path::new(config).join(name);
    if let Ok(txt) = fs::read_to_string(&p) {
        for line in txt.lines() {
            let line = line.split('#').next().unwrap().trim();
            if line.is_empty() {
                continue;
            }
            let (va, why) = match line.find(' ') {
                Some(i) => (&line[..i], &line[i + 1..]),
                None => (line, ""),
            };
            let h = va.trim_start_matches("0x").trim_start_matches("0X");
            let v = u32::from_str_radix(h, 16).unwrap_or_else(|_| panic!("{name}: bad VA {va}"));
            let why = why.trim();
            out.insert(v, if why.is_empty() { name.to_string() } else { why.to_string() });
        }
    }
    out
}

/// `--merge-shared`: the catalogue's functions joined into groups that share code (a block start, via
/// union-find). For each function index: its group's member indices (lead first) when the group has
/// more than one member and may be merged. Members of a group that may not are lifted on their own,
/// as without the option.
fn shared_groups(cat: &Catalog, keep_alone: &dyn Fn(u32) -> bool, float_class: &dyn Fn(u32) -> i64, no_merge: &FxSet<u32>) -> Vec<Option<Rc<Vec<usize>>>> {
    let n = cat.funcs.len();
    let mut par: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut a: usize) -> usize {
        while p[a] != a {
            p[a] = p[p[a]];
            a = p[a];
        }
        a
    }
    let mut first_owner: FxMap<u32, usize> = FxMap::default();
    for (i, f) in cat.funcs.iter().enumerate() {
        for &b in &f.blocks {
            let s = cat.blocks[b as usize].start;
            match first_owner.get(&s) {
                None => {
                    first_owner.insert(s, i);
                }
                Some(&o) => {
                    let (x, y) = (find(&mut par, o), find(&mut par, i));
                    if x != y {
                        par[x] = y;
                    }
                }
            }
        }
    }
    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let r = find(&mut par, i);
        members.entry(r).or_default().push(i);
    }
    let mut out: Vec<Option<Rc<Vec<usize>>>> = vec![None; n];
    for (_, mut m) in members {
        if m.len() < 2 {
            continue;
        }
        // no_merge: a lead's address leaves its whole group unmerged; any other member's leaves the group
        m.sort_by_key(|&i| (cat.funcs[i].alias, cat.funcs[i].address));
        if no_merge.contains(&cat.funcs[m[0]].address) {
            continue;
        }
        m.retain(|&i| !no_merge.contains(&cat.funcs[i].address));
        if m.len() < 2 {
            continue;
        }
        let fc = float_class(cat.funcs[m[0]].address);
        if m.iter().any(|&i| keep_alone(cat.funcs[i].address) || float_class(cat.funcs[i].address) != fc) {
            continue;
        }
        // lead: the lowest-address function the catalogue found as a start (not an alias), else the lowest
        let rc = Rc::new(m);
        for &i in rc.iter() {
            out[i] = Some(rc.clone());
        }
    }
    out
}

/// The group's union as one function from its lead: the code every member covers, cut at every
/// member's block start, each piece once. None (lift the members alone) when the pieces don't decode
/// to whole instructions (overlapping decodings) or the union passes 64 KB of code.
fn rebuild_group(md: &mut Decoder, img: &[u8], base: u32, cat: &Catalog, members: &[usize]) -> Option<LFunc> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut starts: Vec<u32> = Vec::new();
    for &i in members {
        for &b in &cat.funcs[i].blocks {
            let blk = &cat.blocks[b as usize];
            ranges.push((blk.start, blk.end));
            starts.push(blk.start);
        }
    }
    ranges.sort_unstable();
    starts.sort_unstable();
    starts.dedup();
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for (s, e) in ranges {
        match spans.last_mut() {
            Some(l) if s <= l.1 => l.1 = l.1.max(e),
            _ => spans.push((s, e)),
        }
    }
    if spans.iter().map(|&(s, e)| (e - s) as u64).sum::<u64>() > 65536 {
        return None;
    }
    let mut blocks = Vec::new();
    let mut k = 0;
    for &(lo, hi) in &spans {
        while k < starts.len() && starts[k] < lo {
            k += 1;
        }
        let mut cuts: Vec<u32> = Vec::new();
        while k < starts.len() && starts[k] < hi {
            cuts.push(starts[k]);
            k += 1;
        }
        for (j, &s) in cuts.iter().enumerate() {
            let e = if j + 1 < cuts.len() { cuts[j + 1] } else { hi };
            let lo_i = (s - base) as usize;
            let hi_i = ((e - base) as usize).min(img.len());
            let code = if lo_i < hi_i { &img[lo_i..hi_i] } else { &[][..] };
            let mut ins = Vec::new();
            let mut end = s as u64;
            md.each(code, s, |i| {
                let mut m = i.mnemonic().to_string();
                if m == "repz ret" || m == "rep ret" {
                    m = "ret".into();
                }
                end = i.address() as u64 + i.size() as u64;
                ins.push(Ins { address: i.address(), size: i.size(), mnemonic: m, op_str: i.op_str().to_string(), bytes: i.bytes().to_vec(), ops: i.ops() });
                true
            });
            if end != e as u64 {
                return None;
            }
            blocks.push(LBlock { start: s, instructions: ins });
        }
    }
    let mut jt: Vec<u32> = members.iter().flat_map(|&i| cat.funcs[i].jump_targets.iter().copied()).collect();
    jt.sort_unstable();
    jt.dedup();
    Some(LFunc { address: cat.funcs[members[0]].address, blocks, jump_targets: jt })
}

pub(crate) fn rebuild(md: &mut Decoder, img: &[u8], base: u32, cat: &Catalog, fd: &CFunc) -> LFunc {
    let mut blocks = Vec::with_capacity(fd.blocks.len());
    for &bi in &fd.blocks {
        let blk = &cat.blocks[bi as usize];
        let (s, e) = (&blk.start, &blk.end);
        let lo = (*s - base) as usize;
        let hi = ((*e - base) as usize).min(img.len());
        let code = if lo < hi { &img[lo..hi] } else { &[][..] };
        let mut ins = Vec::new();
        md.each(code, *s, |i| {
            let mut m = i.mnemonic().to_string();
            if m == "repz ret" || m == "rep ret" {
                m = "ret".into();
            }
            ins.push(Ins { address: i.address(), size: i.size(), mnemonic: m, op_str: i.op_str().to_string(), bytes: i.bytes().to_vec(), ops: i.ops() });
            true
        });
        blocks.push(LBlock { start: *s, instructions: ins });
    }
    LFunc { address: fd.address, blocks, jump_targets: fd.jump_targets.clone() }
}

/// Python's json.dumps(..., indent=1) for the few shapes lift_stats.json has
pub enum J {
    I(i64),
    S(String),
    L(Vec<J>),
    D(Vec<(String, J)>),
}

pub fn dump_indent(v: &J, level: usize, out: &mut String) {
    use crate::json::py_str;
    match v {
        J::I(i) => out.push_str(&i.to_string()),
        J::S(s) => py_str(s, out),
        J::L(xs) => {
            if xs.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (k, x) in xs.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(level + 1));
                dump_indent(x, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(level));
            out.push(']');
        }
        J::D(kv) => {
            if kv.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (k, (key, x)) in kv.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(level + 1));
                py_str(key, out);
                out.push_str(": ");
                dump_indent(x, level + 1, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(level));
            out.push('}');
        }
    }
}

fn write_if_changed(outdir: &str, name: &str, text: &str, stale: &mut FxSet<String>) {
    stale.remove(name);
    let p = Path::new(outdir).join(name);
    if let Ok(old) = fs::read(&p) {
        if old == text.as_bytes() {
            return;
        }
    }
    fs::write(&p, text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
}

/// `split`: functions per file (run_lift.py's 400); `split_bytes`: also close a file once its C reaches that
/// many bytes (0: never), so one compile of it fits a handheld's memory.
/// `merge`: lift each group of functions that share code once (see `shared_groups`), except the groups
/// whose lead is in `no_merge`. Returns the leads of the groups merged.
pub fn cmd_lift(exe: &str, catalog_path: &str, outdir: &str, split: usize, split_bytes: usize, prefix: &str, config: &str, merge: bool, no_merge: &FxSet<u32>, clif: bool) -> Vec<u32> {
    let pe = Pe::load(exe);
    let iat = pe.iat_map();
    let module = exe.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(exe).to_string();
    let base = pe.image_base;
    let img = pe.mapped_image();
    let cat = Catalog::read(catalog_path);
    let fds = &cat.funcs;
    let lifted: FxSet<u32> = fds.iter().map(|f| f.address).collect();
    let empty = BTreeMap::new();
    let (overrides, excluded, hooks, setjmp_raw, skippable_raw) = if prefix.is_empty() {
        (va_list(config, "overrides.txt"), va_list(config, "exclude.txt"), va_list(config, "hooks.txt"), va_list(config, "setjmp.txt"), va_list(config, "skippable.txt"))
    } else {
        (empty.clone(), empty.clone(), empty.clone(), empty.clone(), empty.clone())
    };
    let skippable: BTreeMap<u32, i64> = skippable_raw.iter().map(|(&va, rest)| (va, rest.split_whitespace().next().unwrap().parse().unwrap())).collect();
    let mut call_rewrites: Vec<(String, String)> = Vec::new();
    for (&va, kind) in &setjmp_raw {
        let kind = kind.split_whitespace().next().unwrap_or("");
        let call = format!("RECOMP_CALL(sub_{va:08X});");
        if kind == "setjmp" {
            call_rewrites.push((call, format!("RECOMP_SETJMP_CALL(sub_{va:08X});")));
        } else if kind == "longjmp" {
            call_rewrites.push((call, "RECOMP_CALL(port_longjmp);".into()));
        }
    }
    let mut md = Decoder::new(true);
    let mut lifter = Lifter::new(&iat, &lifted, hooks.keys().copied().collect());
    // --clif: functions the Cranelift backend covers go to an object; their C is still written (to clifc_*
    // files, read by the lw analysis only) so the x87 depth analysis sees every function as before
    #[cfg(feature = "clif")]
    let hook_sites: FxSet<u32> = hooks.keys().copied().collect();
    #[cfg(feature = "clif")]
    let rewritten_calls: FxSet<u32> = setjmp_raw.keys().copied().collect();
    // (the functions Cranelift compiled: see clif_stage1, run once the groups are known)
    #[cfg(feature = "clif")]
    let mut clif_set: Option<FxSet<u32>> = None;
    #[cfg(not(feature = "clif"))]
    if clif {
        eprintln!("[!] --clif: this fo2recomp was built without the \"clif\" feature; everything goes to C");
    }
    let mut clif_chunk: Vec<String> = Vec::new();
    let (mut clif_bytes, mut clif_idx) = (0usize, 0usize);
    fs::create_dir_all(outdir).unwrap();
    let mut stale: FxSet<String> = fs::read_dir(outdir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{prefix}recomp_")) && (n.ends_with(".c") || n.ends_with(".h")))
        .collect();
    let (mut overridden, mut n_excluded, mut icall, mut itail, mut setjmp_rw, mut n_skippable) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let mut unimpl: Vec<(String, i64)> = Vec::new();
    let mut unimpl_sites: Vec<(String, Vec<String>)> = Vec::new();
    let failed: Vec<(u32, String)> = Vec::new();
    let mut entries: Vec<u32> = Vec::new();
    let t0 = Instant::now();
    let mut chunk: Vec<String> = Vec::new();
    let mut chunk_bytes = 0usize;
    let (mut idx, mut lines_total) = (0usize, 0usize);
    let header = |p: &str| {
        format!(
            "/* AUTO-GENERATED from {module} by run_lift.py (pcrecomp lift32). DO NOT EDIT, DO NOT COMMIT. */\n#define RECOMP_GENERATED_CODE\n#include \"recomp_types.h\"\n#include \"{p}recomp_funcs.h\"\n#include <math.h>\n#include <string.h>\n\n"
        )
    };
    let flush = |chunk: &mut Vec<String>, idx: &mut usize, lines_total: &mut usize, stale: &mut FxSet<String>| {
        if chunk.is_empty() {
            return;
        }
        let body = chunk.join("\n\n");
        let name = format!("{prefix}recomp_{:04}.c", *idx);
        let text = header(prefix) + &body;
        write_if_changed(outdir, &name, &text, stale);
        *lines_total += body.matches('\n').count();
        *idx += 1;
        chunk.clear();
    };

    let n_total = fds.len();
    // --merge-shared: functions that must stay alone (replaced, excluded, skippable), and the x87
    // float range each address falls in (a body is in float or double as a whole)
    let groups: Vec<Option<Rc<Vec<usize>>>> = if merge {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        if prefix.is_empty() {
            for line in fs::read_to_string(Path::new(config).join("x87_float.txt")).unwrap_or_default().lines() {
                let f: Vec<&str> = line.split('#').next().unwrap().split_whitespace().collect();
                if f.len() >= 2 {
                    let h = |x: &str| u32::from_str_radix(x.trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap();
                    ranges.push((h(f[0]), h(f[1])));
                }
            }
        }
        let keep_alone = |a: u32| overrides.contains_key(&a) || excluded.contains_key(&a) || skippable.contains_key(&a);
        let float_class = |a: u32| ranges.iter().position(|r| r.0 <= a && a < r.1).map_or(-1, |p| p as i64);
        shared_groups(&cat, &keep_alone, &float_class, no_merge)
    } else {
        vec![None; fds.len()]
    };
    let mut grouped_done: FxSet<u32> = FxSet::default();
    #[cfg(feature = "clif")]
    if clif {
        let env = crate::clifgen::Env { iat: &iat, lifted: &lifted, hook_sites: &hook_sites, rewritten_calls: &rewritten_calls };
        let skip = |a: u32| overrides.contains_key(&a) || excluded.contains_key(&a) || skippable.contains_key(&a);
        clif_set = Some(clif_stage1(&cat, &img, base, &groups, &env, prefix, &skip, outdir));
        eprintln!("[*] clif: {} functions compiled by Cranelift ({:.1}s)", clif_set.as_ref().unwrap().len(), t0.elapsed().as_secs_f64());
    }
    let (mut n_groups, mut n_grouped) = (0i64, 0i64);
    let mut leads: Vec<u32> = Vec::new();
    for (n, fd) in fds.iter().enumerate() {
        let a = fd.address;
        if grouped_done.contains(&a) {
            continue;
        }
        let mut group_code: Option<(String, Vec<u32>)> = None;
        if let Some(g) = &groups[n] {
            if let Some(u) = rebuild_group(&mut md, &img, base, &cat, g) {
                let extra: Vec<u32> = g[1..].iter().map(|&i| fds[i].address).collect();
                let mut code = lifter.lift_group(&u, &extra);
                for (old, new) in &call_rewrites {
                    if code.contains(old.as_str()) {
                        code = code.replace(old.as_str(), new);
                        setjmp_rw += 1;
                    }
                }
                // --clif: the body through Cranelift (its C to the clifc_ analysis files), the wrappers stay C
                #[cfg(feature = "clif")]
                if let Some(cs) = clif_set.as_ref() {
                    if cs.contains(&u.address) {
                        // the wrappers follow the body: "\n\nvoid sub_X(void) { RECOMP_GROUP_ENTRY(...) }"
                        let cut = code.find("\n\nvoid sub_").filter(|&p| code[p..].lines().nth(2).map_or(false, |l| l.contains("RECOMP_GROUP_ENTRY"))).unwrap_or(code.len());
                        let body = code[..cut].to_string();
                        clif_bytes += body.len() + 2;
                        clif_chunk.push(body);
                        code = code[cut..].trim_start_matches('\n').to_string();
                    }
                }
                let mut all = vec![u.address];
                all.extend(extra);
                n_groups += 1;
                leads.push(u.address);
                n_grouped += all.len() as i64;
                group_code = Some((code, all));
            }
        }
        let mut to_clif = false;
        let code: String = if let Some((code, all)) = &group_code {
            for &m in all {
                grouped_done.insert(m);
            }
            code.clone()
        } else if let Some(why) = overrides.get(&a) {
            overridden += 1;
            format!(
                "/* OVERRIDE: {why} */\nvoid sub_{a:08X}(void) {{ recomp_func_t _f = recomp_lookup_manual(0x{a:08X}u); if (_f) {{ _f(); return; }} RECOMP_UNIMPL(0x{a:08X}u, \"override missing\"); }}"
            )
        } else if let Some(why) = excluded.get(&a) {
            n_excluded += 1;
            format!("/* EXCLUDED: {why} */\nvoid sub_{a:08X}(void) {{ RECOMP_UNIMPL(0x{a:08X}u, \"excluded: not code\"); }}")
        } else {
            let f = rebuild(&mut md, &img, base, &cat, fd);
            let mut code = lifter.lift_function(&f);
            for (old, new) in &call_rewrites {
                if code.contains(old.as_str()) {
                    code = code.replace(old.as_str(), new);
                    setjmp_rw += 1;
                }
            }
            if let Some(bytes) = skippable.get(&a) {
                let hook = format!("RECOMP_HOOK(0x{a:08X}u);");
                assert!(code.contains(&hook), "skippable function without its hook: {a:08X}");
                let with = format!(
                    "{hook} {{ extern uint32_t g_recomp_skip_function; if (g_recomp_skip_function) {{ g_recomp_skip_function = 0; RECOMP_FLAGS_OUT(); esp += {bytes}; RECOMP_RETURN(); }} }}"
                );
                code = code.replacen(&hook, &with, 1);
                n_skippable += 1;
            }
            #[cfg(feature = "clif")]
            if let Some(cs) = clif_set.as_ref() {
                to_clif = cs.contains(&a);
            }
            code
        };
        for line in code.split('\n') {
            if let Some(p) = line.find("RECOMP_UNIMPL(") {
                let key = if line.contains('"') {
                    let after = &line[p + "RECOMP_UNIMPL(".len()..];
                    let q = after.split('"').nth(1).unwrap_or("");
                    q.split_whitespace().next().unwrap_or("").to_string()
                } else {
                    "?".to_string()
                };
                match unimpl.iter_mut().find(|(k, _)| *k == key) {
                    Some(e) => e.1 += 1,
                    None => unimpl.push((key.clone(), 1)),
                }
                let site = format!("{a:08X}");
                match unimpl_sites.iter_mut().find(|(k, _)| *k == key) {
                    Some(e) => {
                        if e.1.len() < 10 {
                            e.1.push(site)
                        }
                    }
                    None => unimpl_sites.push((key, vec![site])),
                }
            }
            if line.contains("RECOMP_ICALL(") {
                icall += 1;
            }
            if line.contains("RECOMP_ITAIL(") {
                itail += 1;
            }
        }
        if to_clif {
            clif_bytes += code.len() + 2;
            clif_chunk.push(code);
            if split_bytes > 0 && clif_bytes >= split_bytes * 4 {
                let name = format!("clifc_{prefix}recomp_{clif_idx:04}.c");
                write_if_changed(outdir, &name, &(header(prefix) + &clif_chunk.join("

")), &mut stale);
                clif_chunk.clear();
                clif_bytes = 0;
                clif_idx += 1;
            }
            match &group_code {
                Some((_, all)) => entries.extend(all.iter().copied()),
                None => entries.push(a),
            }
            continue;
        }
        chunk_bytes += code.len() + 2;
        chunk.push(code);
        match &group_code {
            Some((_, all)) => entries.extend(all.iter().copied()),
            None => entries.push(a),
        }
        if chunk.len() >= split || (split_bytes > 0 && chunk_bytes >= split_bytes) {
            chunk_bytes = 0;
            flush(&mut chunk, &mut idx, &mut lines_total, &mut stale);
            eprintln!("[*] {}/{} lifted ({:.0}s)", n + 1, n_total, t0.elapsed().as_secs_f64());
        }
    }
    flush(&mut chunk, &mut idx, &mut lines_total, &mut stale);
    if !clif_chunk.is_empty() {
        let name = format!("clifc_{prefix}recomp_{clif_idx:04}.c");
        write_if_changed(outdir, &name, &(header(prefix) + &clif_chunk.join("\n\n")), &mut stale);
    }
    let _ = n_skippable;
    if merge {
        eprintln!("[*] merge-shared: {n_groups} groups hold {n_grouped} functions");
    }

    let mut s = String::from("/* AUTO-GENERATED. DO NOT EDIT. */\n#pragma once\n#include <stdint.h>\n");
    for a in &entries {
        s += &format!("void sub_{a:08X}(void);\n");
    }
    write_if_changed(outdir, &format!("{prefix}recomp_funcs.h"), &s, &mut stale);
    let mut sorted = entries.clone();
    sorted.sort_unstable();
    let mut s = format!(
        "/* AUTO-GENERATED. DO NOT EDIT. */\n#include \"recomp_types.h\"\n#include \"{prefix}recomp_funcs.h\"\n\nconst recomp_dispatch_entry_t {prefix}recomp_dispatch_table[] = {{\n"
    );
    for a in &sorted {
        s += &format!("    {{ 0x{a:08X}u, sub_{a:08X} }},\n");
    }
    s += &format!("}};\nconst uint32_t {prefix}recomp_dispatch_count = {};\n", entries.len());
    write_if_changed(outdir, &format!("{prefix}recomp_dispatch.c"), &s, &mut stale);
    let mut s = format!(
        "/* AUTO-GENERATED: IAT slot -> import name, for diagnostics. */\n#include <stdint.h>\ntypedef struct {{ uint32_t slot; const char* name; }} nfs_import_name_t;\nconst nfs_import_name_t {prefix}nfs_import_names[] = {{\n"
    );
    for (slot, (dll, nm)) in &iat {
        s += &format!("    {{ 0x{slot:08X}u, \"{dll}!{nm}\" }},\n");
    }
    s += "    { 0, 0 } };\n";
    write_if_changed(outdir, &format!("{prefix}recomp_imports.c"), &s, &mut stale);
    for f in stale.iter() {
        let _ = fs::remove_file(Path::new(outdir).join(f));
    }

    let mut most = unimpl.clone();
    most.sort_by(|a, b| b.1.cmp(&a.1)); // stable: ties keep first-seen order, like Counter.most_common
    let total: i64 = unimpl.iter().map(|x| x.1).sum();
    let stats = J::D(vec![
        ("functions".into(), J::I(entries.len() as i64)),
        ("files".into(), J::I(idx as i64)),
        ("c_lines".into(), J::I(lines_total as i64)),
        ("lift_failures".into(), J::I(failed.len() as i64)),
        ("failures".into(), J::L(failed.iter().take(200).map(|(a, e)| J::L(vec![J::I(*a as i64), J::S(e.clone())])).collect())),
        ("unimplemented_total".into(), J::I(total)),
        ("unimplemented".into(), J::D(most.iter().map(|(k, v)| (k.clone(), J::I(*v))).collect())),
        ("unimplemented_sites".into(), J::D(unimpl_sites.iter().map(|(k, v)| (k.clone(), J::L(v.iter().map(|s| J::S(s.clone())).collect()))).collect())),
        ("overridden".into(), J::I(overridden)),
        ("excluded".into(), J::I(n_excluded)),
        ("icall_sites".into(), J::I(icall)),
        ("itail_sites".into(), J::I(itail)),
        ("setjmp_rewrites".into(), J::I(setjmp_rw)),
        ("seconds".into(), J::I(t0.elapsed().as_secs_f64().round() as i64)),
    ]);
    let mut out = String::new();
    dump_indent(&stats, 0, &mut out);
    fs::write(Path::new(outdir).join(format!("{prefix}lift_stats.json")), out).unwrap(); // LF: what Python writes on Linux
    eprintln!("[*] {} functions, {} files, {} C lines, {} unimplemented", entries.len(), idx, lines_total, total);
    leads
}

/// `fo2recomp lift --clif`, second stage (pipeline, after the lw analysis): the x87 functions (and merged group bodies)
/// in the local window scheme, not in float mode, compiled by Cranelift with what the analysis decided for them. Their C
/// leaves the files clang compiles (for clifc2_*: kept for FO2_CLIF_DUAL builds). `merge`/`no_merge`: the lift's own.
#[cfg(feature = "clif")]
pub fn clif_x87_pass(exe: &str, catalog_path: &str, outdir: &str, prefix: &str, config: &str, merge: bool, no_merge: &FxSet<u32>) {
    use crate::clifgen::{Backend, Env, LwInfo};
    let t0 = Instant::now();
    let pe = Pe::load(exe);
    let iat = pe.iat_map();
    let base = pe.image_base;
    let img = pe.mapped_image();
    let cat = Catalog::read(catalog_path);
    let fds = &cat.funcs;
    let lifted: FxSet<u32> = fds.iter().map(|f| f.address).collect();
    let empty = BTreeMap::new();
    let (overrides, excluded, hooks, setjmp_raw, skippable_raw) = if prefix.is_empty() {
        (va_list(config, "overrides.txt"), va_list(config, "exclude.txt"), va_list(config, "hooks.txt"), va_list(config, "setjmp.txt"), va_list(config, "skippable.txt"))
    } else {
        (empty.clone(), empty.clone(), empty.clone(), empty.clone(), empty.clone())
    };
    let hook_sites: FxSet<u32> = hooks.keys().copied().collect();
    let rewritten_calls: FxSet<u32> = setjmp_raw.keys().copied().collect();
    let env = Env { iat: &iat, lifted: &lifted, hook_sites: &hook_sites, rewritten_calls: &rewritten_calls };
    // the analysis: nfs_lw_info.json (per function) and nfs_lw.h (NFS_FPD_sub_X)
    let info: serde_json::Value = serde_json::from_str(&fs::read_to_string(Path::new(outdir).join("nfs_lw_info.json")).unwrap()).unwrap();
    let mut fpd: FxMap<u32, i32> = FxMap::default();
    for line in fs::read_to_string(Path::new(outdir).join("nfs_lw.h")).unwrap_or_default().lines() {
        if let Some(r) = line.strip_prefix("#define NFS_FPD_sub_") {
            if let (Ok(a), Some(v)) = (u32::from_str_radix(&r[..8], 16), r[8..].trim().strip_prefix('(').and_then(|s| s.strip_suffix(')'))) {
                if let Ok(v) = v.trim().parse::<i32>() {
                    fpd.insert(a, v);
                }
            }
        }
    }
    // the C files clang compiles, the functions already in the integer stage, and the float-mode ones
    let is_src = |n: &str| n.starts_with(&format!("{prefix}recomp_")) && n.ends_with(".c") && n[prefix.len() + 7..n.len() - 2].bytes().all(|b| b.is_ascii_digit());
    let mut srcs: Vec<String> = fs::read_dir(outdir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| is_src(n)).collect();
    srcs.sort();
    let mut float_fns: FxSet<u32> = FxSet::default();
    for n in &srcs {
        let s = fs::read_to_string(Path::new(outdir).join(n)).unwrap();
        let mut pos = 0;
        while let Some(p) = s[pos..].find("#define NFS_LW_T float") {
            let at = pos + p;
            if let Some(q) = s[at..].find("\nvoid sub_") {
                if let Ok(a) = u32::from_str_radix(&s[at + q + 10..at + q + 18], 16) {
                    float_fns.insert(a);
                }
            }
            pos = at + 1;
        }
    }
    let done1: FxSet<u32> = fs::read_to_string(Path::new(outdir).join(format!("{prefix}clif_thunks.c")))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.find("void sub_").and_then(|p| u32::from_str_radix(&l[p + 9..p + 17], 16).ok()))
        .collect();
    let lw_info = |a: u32| -> Option<LwInfo> {
        let r = info.get(format!("sub_{a:08X}"))?;
        if !r["lw"].as_bool().unwrap_or(false) {
            return None;
        }
        Some(LwInfo {
            k: r["k"].as_i64().unwrap_or(8) as i32,
            icd: r["icd"].as_array().map(|v| v.iter().map(|x| x.as_i64().unwrap_or(0) as i32).collect()).unwrap_or_default(),
            cgs: r["cgs"].as_array().map(|v| v.iter().map(|x| (x[0].as_str().unwrap_or("").to_string(), x[1].as_i64().unwrap_or(0) as i32)).collect()).unwrap_or_default(),
            entry_depths: r.get("entry_depths").and_then(|v| v.as_array()).map(|v| v.iter().map(|x| (x[0].as_u64().unwrap_or(0) as u32, x[1].as_i64().unwrap_or(0) as i32)).collect()).unwrap_or_default(),
        })
    };
    // the same functions and groups as the lift
    let groups: Vec<Option<Rc<Vec<usize>>>> = if merge {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        if prefix.is_empty() {
            for line in fs::read_to_string(Path::new(config).join("x87_float.txt")).unwrap_or_default().lines() {
                let f: Vec<&str> = line.split('#').next().unwrap().split_whitespace().collect();
                if f.len() >= 2 {
                    let h = |x: &str| u32::from_str_radix(x.trim_start_matches("0x").trim_start_matches("0X"), 16).unwrap();
                    ranges.push((h(f[0]), h(f[1])));
                }
            }
        }
        let keep_alone = |a: u32| overrides.contains_key(&a) || excluded.contains_key(&a) || skippable_raw.contains_key(&a);
        let float_class = |a: u32| ranges.iter().position(|r| r.0 <= a && a < r.1).map_or(-1, |p| p as i64);
        shared_groups(&cat, &keep_alone, &float_class, no_merge)
    } else {
        vec![None; fds.len()]
    };
    // the candidates (a function, or a group's members), in catalogue order, then compiled on every core: each thread
    // takes every n-th unit into its own Cranelift module and object
    let mut md = Decoder::new(true);
    let mut seen: FxSet<u32> = FxSet::default();
    let mut units: Vec<(usize, Vec<usize>)> = Vec::new();
    for (n, fd) in fds.iter().enumerate() {
        if seen.contains(&fd.address) {
            continue;
        }
        let members: Vec<usize> = match &groups[n] {
            Some(g) if rebuild_group(&mut md, &img, base, &cat, g).is_some() => {
                for &i in g.iter() {
                    seen.insert(fds[i].address);
                }
                g.to_vec()
            }
            // as the lift: a group that cannot be rebuilt has its members lifted alone
            _ => Vec::new(),
        };
        let a = if members.is_empty() { fd.address } else { fds[members[0]].address };
        if done1.contains(&a) || float_fns.contains(&a) || overrides.contains_key(&a) || excluded.contains_key(&a) || skippable_raw.contains_key(&a) {
            continue;
        }
        if lw_info(a).is_none() {
            continue;
        }
        units.push((n, members));
    }
    let tried = units.len();
    let nthreads = clif_threads();
    let results: Vec<(Vec<u8>, Vec<u32>, usize)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..nthreads)
            .map(|k| {
                let (units, cat, img, env, fpd, lw_info) = (&units, &cat, &img, &env, &fpd, &lw_info);
                sc.spawn(move || {
                    let mut md = Decoder::new(true);
                    let mut be = Backend::named(prefix, &format!("clif2_t{k}"));
                    let mut ng = 0usize;
                    for (n, members) in units.iter().skip(k).step_by(nthreads) {
                        let (f, extra) = if members.is_empty() {
                            (rebuild(&mut md, img, base, cat, &cat.funcs[*n]), Vec::new())
                        } else {
                            let u = rebuild_group(&mut md, img, base, cat, members).unwrap();
                            (u, members[1..].iter().map(|&i| cat.funcs[i].address).collect::<Vec<u32>>())
                        };
                        let li = lw_info(f.address).unwrap();
                        if be.try_x87(&f, env, &extra, &li, fpd) && !extra.is_empty() {
                            ng += 1;
                        }
                    }
                    let (obj, compiled) = be.finish_parts();
                    (obj, compiled, ng)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut all: Vec<u32> = Vec::new();
    let mut n_groups = 0;
    for f in fs::read_dir(outdir).unwrap().filter_map(|e| e.ok()) {
        let name = f.file_name().to_string_lossy().into_owned();
        if name.starts_with(&format!("{prefix}clif2_t")) && name.ends_with(".o") {
            let _ = fs::remove_file(f.path());
        }
    }
    for (k, (obj, compiled, ng)) in results.into_iter().enumerate() {
        fs::write(Path::new(outdir).join(format!("{prefix}clif2_t{k}.o")), obj).unwrap();
        all.extend(compiled);
        n_groups += ng;
    }
    all.sort_unstable();
    let moved: FxSet<u32> = all.iter().copied().collect();
    let n = all.len();
    let (thunks, ren) = crate::clifgen::thunks_text(&all);
    let _ = fs::remove_file(Path::new(outdir).join(format!("{prefix}clif2.o")));
    fs::write(Path::new(outdir).join(format!("{prefix}clif2_rename.h")), ren).unwrap();
    fs::write(Path::new(outdir).join(format!("{prefix}clif2_thunks.c")), thunks).unwrap();
    // their C out of the files clang compiles (a body runs from its head to the next head: a group's wrappers stay)
    let mut kept = String::from("/* AUTO-GENERATED: the C of the functions fo2recomp's x87 Cranelift stage compiled (FO2_CLIF_DUAL builds only) */\n#define RECOMP_GENERATED_CODE\n#include \"recomp_types.h\"\n");
    kept += &format!("#include \"{prefix}recomp_funcs.h\"\n#include <math.h>\n#include <string.h>\n\n");
    for name in &srcs {
        let p = Path::new(outdir).join(name);
        let s = fs::read_to_string(&p).unwrap();
        let heads: Vec<(usize, u32)> = s
            .match_indices("void sub_")
            .filter(|(at, _)| *at == 0 || s.as_bytes()[at - 1] == b'\n')
            .filter_map(|(at, _)| u32::from_str_radix(&s[at + 9..at + 17], 16).ok().filter(|_| s[at + 17..].starts_with("(void) {")).map(|a| (at, a)))
            .collect();
        if !heads.iter().any(|(_, a)| moved.contains(a)) {
            continue;
        }
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for (k, &(at, a)) in heads.iter().enumerate() {
            if !moved.contains(&a) || s[at..].starts_with(&format!("void sub_{a:08X}(void) {{ RECOMP_GROUP_ENTRY")) {
                continue;
            }
            let mut end = heads.get(k + 1).map_or(s.len(), |h| h.0);
            // x87float's preamble of a float-mode function that follows stays with that function
            if let Some(q) = s[at..end].find("#undef NFS_LW_T\n#define NFS_LW_T float") {
                end = at + q;
            }
            out.push_str(&s[last..at]);
            kept.push_str(&s[at..end]);
            kept.push('\n');
            last = end;
        }
        out.push_str(&s[last..]);
        fs::write(&p, out).unwrap();
    }
    fs::write(Path::new(outdir).join(format!("clifc2_{prefix}recomp_0000.c")), kept).unwrap();
    eprintln!("[*] clif x87: {n} of {tried} candidates compiled by Cranelift ({n_groups} group bodies) ({:.1}s)", t0.elapsed().as_secs_f64());
}


/// --clif, stage 1 (in the lift): every function (or merged group body) Cranelift can take, compiled on every core: each
/// thread takes every n-th unit into its own module and object ({prefix}clif_t{k}.o); the thunks and rename header for
/// all of them. Returns the compiled entries (a group: its lead), whose C then goes to the clifc_ files.
#[cfg(feature = "clif")]
fn clif_stage1(cat: &Catalog, img: &[u8], base: u32, groups: &[Option<Rc<Vec<usize>>>], env: &crate::clifgen::Env, prefix: &str, skip: &dyn Fn(u32) -> bool, outdir: &str) -> FxSet<u32> {
    use crate::clifgen::Backend;
    let fds = &cat.funcs;
    let mut md = Decoder::new(true);
    let mut seen: FxSet<u32> = FxSet::default();
    let mut units: Vec<(usize, Vec<usize>)> = Vec::new();
    for (n, fd) in fds.iter().enumerate() {
        if seen.contains(&fd.address) {
            continue;
        }
        match &groups[n] {
            Some(g) if rebuild_group(&mut md, img, base, cat, g).is_some() => {
                for &i in g.iter() {
                    seen.insert(fds[i].address);
                }
                units.push((n, g.to_vec()));
            }
            _ => {
                if !skip(fd.address) {
                    units.push((n, Vec::new()));
                }
            }
        }
    }
    let nthreads = clif_threads();
    let results: Vec<(Vec<u8>, Vec<u32>)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..nthreads)
            .map(|k| {
                let units = &units;
                sc.spawn(move || {
                    let mut md = Decoder::new(true);
                    let mut be = Backend::named(prefix, &format!("clif_t{k}"));
                    for (n, members) in units.iter().skip(k).step_by(nthreads) {
                        if members.is_empty() {
                            let f = rebuild(&mut md, img, base, cat, &cat.funcs[*n]);
                            be.try_function(&f, env);
                        } else {
                            let u = rebuild_group(&mut md, img, base, cat, members).unwrap();
                            let extra: Vec<u32> = members[1..].iter().map(|&i| cat.funcs[i].address).collect();
                            be.try_group(&u, env, &extra);
                        }
                    }
                    be.finish_parts()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for f in fs::read_dir(outdir).unwrap().filter_map(|e| e.ok()) {
        let name = f.file_name().to_string_lossy().into_owned();
        if name == format!("{prefix}clif.o") || (name.starts_with(&format!("{prefix}clif_t")) && name.ends_with(".o")) {
            let _ = fs::remove_file(f.path());
        }
    }
    let mut all: Vec<u32> = Vec::new();
    for (k, (obj, compiled)) in results.into_iter().enumerate() {
        fs::write(Path::new(outdir).join(format!("{prefix}clif_t{k}.o")), obj).unwrap();
        all.extend(compiled);
    }
    all.sort_unstable();
    let (thunks, ren) = crate::clifgen::thunks_text(&all);
    fs::write(Path::new(outdir).join(format!("{prefix}clif_rename.h")), ren).unwrap();
    fs::write(Path::new(outdir).join(format!("{prefix}clif_thunks.c")), thunks).unwrap();
    all.into_iter().collect()
}

/// Threads for the Cranelift stages: the cores, at most 4; FO2_THREADS sets it (1 when memory is short: each thread
/// holds its own functions' code until the end, R36S 309 MB peak with 1 against 424 MB with 4).
#[cfg(feature = "clif")]
fn clif_threads() -> usize {
    std::env::var("FO2_THREADS").ok().and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(4)).clamp(1, 16)
}

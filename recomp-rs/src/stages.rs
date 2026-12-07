//! The port's small pipeline stages, each written the way its Python wrote it:
//!   vtable_seeds    pcrecomp tools/cpp/vtable_scan.py --seeds
//!   rtti_seeds      pcrecomp tools/cpp/rtti.py --seeds
//!   reloc_seeds     scripts/reloc_seeds.py
//!   merge_seeds     scripts/merge_seeds.py
//!   jump_table      scripts/jump_table_seeds.py
//!   sled            scripts/sled_seeds.py
//!   rescue          scripts/data_pointer_rescue.py
//!   prepare_module  scripts/prepare_module.py
//!   filter          scripts/reachable_filter.py

use crate::catalog::Catalog;
use crate::cs::{Decoder, OP_MEM};
use crate::disasm::Disassembler;
use crate::fx::{FxMap, FxSet};
use crate::json::py_dump;
use crate::pe::Pe;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// int.from_bytes(img[o:o+4], "little"): fewer bytes at the end of the buffer
fn dword_py(img: &[u8], o: i64) -> u32 {
    if o < 0 || o as usize >= img.len() {
        return 0;
    }
    let o = o as usize;
    let mut v = 0u32;
    for (k, &b) in img[o..(o + 4).min(img.len())].iter().enumerate() {
        v |= (b as u32) << (8 * k);
    }
    v
}

fn write_json(path: &str, v: &Value, indent: Option<usize>) {
    let mut s = String::new();
    py_dump(v, indent, 0, &mut s);
    fs::write(path, s).unwrap_or_else(|e| panic!("{path}: {e}"));
}

fn read_json(path: &str) -> Option<Value> {
    let t = fs::read_to_string(path).ok()?;
    Some(serde_json::from_str(t.trim_start_matches('\u{feff}')).unwrap_or_else(|e| panic!("{path}: {e}")))
}

// ---------------------------------------------------------------- seeds

pub fn vtable_seeds(pe: &Pe) -> Vec<u32> {
    const SKIP: [&str; 9] = [".rsrc", ".idata", ".edata", ".reloc", ".tls", ".00cfg", ".pdata", ".didat", ".debug"];
    let mut dis = Disassembler::new(pe);
    let data = &pe.data;
    let mut vts: Vec<Vec<u32>> = Vec::new();
    for s in &pe.sections {
        if s.is_code() || SKIP.contains(&s.name.to_lowercase().as_str()) {
            continue;
        }
        let raw = s.raw_offset as i64;
        let size = (s.raw_size as i64).min(data.len() as i64 - raw);
        if size <= 4 {
            continue;
        }
        let blob = &data[raw as usize..(raw + size) as usize];
        let n = blob.len() as i64 - 4;
        let mut i: i64 = 0;
        while i < n {
            if !dis.is_code_address(u32le(blob, i as usize) as i64) {
                i += 4;
                continue;
            }
            let mut entries = Vec::new();
            let mut j = i;
            while j < n {
                let w = u32le(blob, j as usize);
                if !dis.is_code_address(w as i64) {
                    break;
                }
                entries.push(w);
                j += 4;
            }
            if entries.len() >= 3 {
                vts.push(entries);
                i = j;
            } else {
                i += 4;
            }
        }
    }
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    for e in vts {
        let distinct: BTreeSet<u32> = e.iter().copied().collect();
        if distinct.len() == 1 {
            continue;
        }
        if e.len() >= 4 {
            let diffs: Vec<i64> = e.windows(2).map(|w| w[1] as i64 - w[0] as i64).collect();
            if diffs.iter().all(|&d| d == diffs[0]) && diffs[0] <= 16 {
                continue;
            }
        }
        if e.len() >= 6 {
            let near = e.windows(2).filter(|w| (w[1] as i64 - w[0] as i64).abs() <= 8).count();
            if near as f64 > e.len() as f64 * 0.8 {
                continue;
            }
        }
        seen.extend(e);
    }
    seen.into_iter().filter(|&m| dis.probes_as_function_body(m)).collect()
}

pub fn rtti_seeds(pe: &Pe) -> Vec<u32> {
    let d = &pe.data;
    let secs: Vec<(u32, usize, usize, bool)> = pe
        .sections
        .iter()
        .map(|s| (pe.image_base + s.virtual_address, s.raw_offset as usize, s.raw_size as usize, s.is_code()))
        .collect();
    let code: Vec<(u64, u64)> = secs.iter().filter(|s| s.3).map(|s| (s.0 as u64, s.0 as u64 + s.2 as u64)).collect();
    let raw = |va: u64| -> Option<usize> { secs.iter().find(|s| s.0 as u64 <= va && va < s.0 as u64 + s.2 as u64).map(|s| s.1 + (va - s.0 as u64) as usize) };
    let u32v = |va: u64| -> Option<u32> {
        let r = raw(va)?;
        if r + 4 > d.len() {
            return None;
        }
        Some(u32le(d, r))
    };
    let is_code = |va: u64| code.iter().any(|&(lo, hi)| lo <= va && va < hi);
    // type descriptors: `\.\?A[VU][A-Za-z0-9_@?$]{2,250}@@\x00`
    let mut td: FxMap<u32, ()> = FxMap::default();
    let cls = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'@' | b'?' | b'$');
    for &(v, r, rs, _) in &secs {
        let hi = (r + rs).min(d.len());
        if r >= hi {
            continue;
        }
        let blob = &d[r..hi];
        let mut p = 0usize;
        while p + 4 <= blob.len() {
            if &blob[p..p + 3] == b".?A" && (blob[p + 3] == b'V' || blob[p + 3] == b'U') {
                let mut q = p + 4;
                while q < blob.len() && cls(blob[q]) {
                    q += 1;
                }
                let run = q - (p + 4);
                if q < blob.len() && blob[q] == 0 && run >= 4 && run - 2 <= 250 && &blob[q - 2..q] == b"@@" {
                    td.insert((v as i64 + p as i64 - 8) as u32, ());
                    p = q + 1;
                    continue;
                }
            }
            p += 1;
        }
    }
    let mut cols: FxSet<u32> = FxSet::default();
    for &(v, r, rs, _) in &secs {
        let limit = rs.min(d.len().saturating_sub(r)) as i64;
        let mut off = 0i64;
        while off < (limit - 20).max(0) {
            let o = r + off as usize;
            let (sig, ptd, pcd) = (u32le(d, o), u32le(d, o + 12), u32le(d, o + 16));
            if sig == 0 && td.contains_key(&ptd) && raw(pcd as u64).is_some() {
                cols.insert(v + off as u32);
            }
            off += 4;
        }
    }
    let mut methods: BTreeSet<u32> = BTreeSet::new();
    let mut all: Vec<u32> = Vec::new();
    for &(v, r, rs, _) in &secs {
        let limit = rs.min(d.len().saturating_sub(r)) as i64;
        let mut off = 0i64;
        while off < (limit - 4).max(0) {
            let w = u32le(d, r + off as usize);
            if cols.contains(&w) {
                let start = v as u64 + off as u64 + 4;
                let mut k = 0u64;
                loop {
                    let x = u32v(start + k * 4);
                    if !is_code(x.unwrap_or(0) as u64) {
                        break;
                    }
                    all.push(x.unwrap());
                    k += 1;
                }
            }
            off += 4;
        }
    }
    for m in all {
        // incremental-link stubs: a bare jmp rel32 is followed to its target
        let t = raw(m as u64).and_then(|b| {
            if b + 5 > d.len() || d[b] != 0xE9 {
                return None;
            }
            let rel = i32::from_le_bytes([d[b + 1], d[b + 2], d[b + 3], d[b + 4]]) as i64;
            let t = ((m as i64 + 5 + rel) as u64 & 0xFFFF_FFFF) as u32;
            if is_code(t as u64) {
                Some(t)
            } else {
                None
            }
        });
        methods.insert(t.unwrap_or(m));
    }
    methods.into_iter().collect()
}

fn exec_ranges(pe: &Pe) -> Vec<(u32, u32)> {
    pe.sections
        .iter()
        .filter(|s| s.characteristics & 0x2000_0000 != 0)
        .map(|s| (pe.image_base + s.virtual_address, pe.image_base + s.virtual_address + s.virtual_size))
        .collect()
}

pub fn reloc_seeds(pe: &Pe) -> Vec<u32> {
    let img = pe.mapped_image();
    let code = exec_ranges(pe);
    let mut seeds = BTreeSet::new();
    for (rva, ty) in pe.relocs() {
        if ty != 3 {
            continue;
        }
        let v = dword_py(&img, rva as i64);
        if code.iter().any(|&(lo, hi)| lo <= v && v < hi) {
            seeds.insert(v);
        }
    }
    seeds.into_iter().collect()
}

pub fn write_seed_list(path: &str, addrs: &[u32], note: &str, with_hex: bool, indent: Option<usize>) {
    let v: Vec<Value> = addrs
        .iter()
        .map(|&a| {
            if with_hex {
                json!({"address": a, "address_hex": format!("0x{a:08X}"), "note": note})
            } else {
                json!({"address": a, "note": note})
            }
        })
        .collect();
    write_json(path, &Value::Array(v), indent);
}

/// merge_seeds.py: returns the count it prints
pub fn merge_seeds(dir: &str) -> usize {
    let mut seen = FxSet::default();
    let mut out: Vec<Value> = Vec::new();
    for name in ["vtable_seeds.json", "rtti_seeds.json", "jumptable_seeds.json", "reloc_seeds.json"] {
        let v = match read_json(&format!("{dir}/{name}")) {
            Some(v) => v,
            None => continue,
        };
        for e in v.as_array().unwrap() {
            let a = e["address"].as_i64().unwrap();
            if seen.insert(a) {
                out.push(e.clone());
            }
        }
    }
    write_json(&format!("{dir}/seeds_all.json"), &Value::Array(out.clone()), None);
    out.len()
}

// ---------------------------------------------------------------- jump tables, sleds, rescue

/// jump_table_seeds.py: (address, "jump table <t> via <jmp>") sorted by address
pub fn jump_table_seeds(pe: &Pe, cat: &Catalog) -> Vec<(u32, String)> {
    let base = pe.image_base;
    let img = pe.mapped_image();
    let text = pe.sections.iter().find(|s| s.name == ".text").expect("no .text");
    let (lo, hi) = (base + text.virtual_address, base + text.virtual_address + text.virtual_size);
    let mut md = Decoder::new(true);
    let mut blocks: Vec<(u32, u32)> = cat.funcs.iter().flat_map(|f| f.blocks.iter().map(|&b| (cat.blocks[b as usize].start, cat.blocks[b as usize].end))).collect();
    blocks.sort_unstable();
    blocks.dedup();
    let mut tables: FxSet<u32> = FxSet::default();
    let mut seeds: BTreeMap<u32, String> = BTreeMap::new();
    for (s, e) in blocks {
        let a = (s - base) as usize;
        let b = ((e - base) as usize).min(img.len());
        if a >= b {
            continue;
        }
        let mut found: Vec<(u32, u32)> = Vec::new();
        md.each(&img[a..b], s, |ins| {
            if ins.mnemonic() == "jmp" {
                let ops = ins.ops();
                if ops.len() == 1 && ops[0].kind == OP_MEM && ops[0].scale == 4 && ops[0].index != 0 && ops[0].base == 0 {
                    found.push(((ops[0].disp as u64 & 0xFFFF_FFFF) as u32, ins.address()));
                }
            }
            true
        });
        for (table, at) in found {
            if tables.contains(&table) || !(base <= table && (table as u64) < base as u64 + img.len() as u64) {
                continue;
            }
            tables.insert(table);
            for step in [4i64, -4] {
                let mut off: i64 = if step > 0 { (table - base) as i64 } else { (table - base) as i64 - 4 };
                while 0 <= off && off + 4 <= img.len() as i64 {
                    let t = u32le(&img, off as usize);
                    if !(lo <= t && t < hi) {
                        break;
                    }
                    seeds.entry(t).or_insert_with(|| format!("jump table {table:08x} via {at:08x}"));
                    off += step;
                }
            }
        }
    }
    eprintln!("[*] {} jump tables, {} targets", tables.len(), seeds.len());
    seeds.into_iter().collect()
}

pub fn write_jump_table_seeds(path: &str, seeds: &[(u32, String)]) {
    let v: Vec<Value> = seeds.iter().map(|(a, s)| json!({"address": a, "source": s})).collect();
    write_json(path, &Value::Array(v), None);
}

pub fn read_jump_table_seeds(path: &str) -> Vec<(u32, String)> {
    match read_json(path) {
        Some(Value::Array(v)) => v.iter().map(|e| (e["address"].as_u64().unwrap() as u32, e["source"].as_str().unwrap().to_string())).collect(),
        _ => vec![],
    }
}

/// sled_seeds.py: run entries before `neg r; add r, imm; jmp r` targets, appended to the catalog
pub fn sled(pe: &Pe, cat: &mut Catalog) {
    let base = pe.image_base;
    let img = pe.mapped_image();
    let known: FxSet<u32> = cat.funcs.iter().map(|f| f.address).collect();
    let mut md = Decoder::new(false);
    let mut targets: BTreeSet<u32> = BTreeSet::new();
    for f in &cat.funcs {
        for &bi in &f.blocks {
            let b = &cat.blocks[bi as usize];
            let (a, e) = ((b.start - base) as usize, ((b.end - base) as usize).min(img.len()));
            if a >= e {
                continue;
            }
            let mut ins: Vec<(String, String)> = Vec::new();
            md.each(&img[a..e], b.start, |i| {
                ins.push((i.mnemonic().to_string(), i.op_str().to_string()));
                true
            });
            for w in ins.windows(3) {
                let (x, y, z) = (&w[0], &w[1], &w[2]);
                if x.0 == "neg" && y.0 == "add" && z.0 == "jmp" && y.1.starts_with(&format!("{}, ", x.1)) && z.1 == x.1 {
                    let imm = match y.1.split(", ").nth(1) {
                        Some(t) => t,
                        None => continue,
                    };
                    let end = if let Some(h) = imm.strip_prefix("0x") { i64::from_str_radix(h, 16) } else { imm.parse::<i64>() };
                    let end = match end {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if !(pe.code_start as i64 <= end && end < pe.code_end as i64) {
                        continue;
                    }
                    let op = img[(end - 1 - base as i64) as usize];
                    let mut va = end;
                    while img[(va - 1 - base as i64) as usize] == op && end - va < 64 {
                        va -= 1;
                    }
                    for t in va..=end {
                        targets.insert(t as u32);
                    }
                }
            }
        }
    }
    let n = targets.len();
    let new: Vec<u32> = targets.into_iter().filter(|t| !known.contains(t)).collect();
    let mut dis = Disassembler::new(pe);
    let mut added = 0;
    for va in new {
        if let Some(f) = dis.disassemble_function(va) {
            if !f.blocks.is_empty() {
                cat.add_discovered(&f);
                added += 1;
            }
        }
    }
    cat.sort();
    eprintln!("[*] {n} sled entries, {added} added");
}

/// data_pointer_rescue.py
pub fn rescue(pe: &Pe, cat: &mut Catalog, jt: &[(u32, String)]) {
    let base = pe.image_base;
    let img = pe.mapped_image();
    let code: Vec<(i64, i64)> = pe
        .sections
        .iter()
        .filter(|s| s.characteristics & 0x2000_0000 != 0)
        .map(|s| (s.virtual_address as i64, s.virtual_address as i64 + s.virtual_size as i64))
        .collect();
    let in_code_rva = |rva: i64| code.iter().any(|&(lo, hi)| lo <= rva && rva < hi);
    let known: FxSet<u32> = cat.funcs.iter().map(|f| f.address).collect();
    let tables: BTreeSet<i64> = jt.iter().map(|(_, s)| i64::from_str_radix(s.split_whitespace().nth(2).unwrap(), 16).unwrap() - base as i64).collect();
    let relocs: Vec<u32> = pe.relocs().into_iter().filter(|r| r.1 == 3).map(|r| r.0).collect();
    let reloc_rvas: FxSet<i64> = relocs.iter().map(|&r| r as i64).collect();
    let mut in_table: FxSet<i64> = FxSet::default();
    for &t in &tables {
        let mut p = t;
        while reloc_rvas.contains(&p) && in_code_rva(dword_py(&img, p) as i64 - base as i64) {
            in_table.insert(p);
            p += 4;
        }
    }
    let byte = |rva: i64| -> u8 {
        let i = if rva < 0 { img.len() as i64 + rva } else { rva };
        img[i as usize]
    };
    let starts_code = |rva: i64| -> bool {
        if reloc_rvas.contains(&rva) || byte(rva) == 0 {
            return false;
        }
        matches!(byte(rva - 1), 0xCC | 0x90 | 0xC3) || byte(rva - 3) == 0xC2 || reloc_rvas.contains(&(rva - 4))
    };
    let mut wanted: BTreeSet<u32> = BTreeSet::new();
    for &r in &relocs {
        let r = r as i64;
        if in_table.contains(&r) {
            continue;
        }
        let value = dword_py(&img, r);
        let vr = value as i64 - base as i64;
        if in_code_rva(vr) && !known.contains(&value) && (!in_code_rva(r) || starts_code(vr)) {
            wanted.insert(value);
        }
    }
    let n = wanted.len();
    let mut dis = Disassembler::new(pe);
    let mut added = 0;
    for va in wanted {
        if let Some(f) = dis.disassemble_function(va) {
            if !f.blocks.is_empty() {
                cat.add_discovered(&f);
                added += 1;
            }
        }
    }
    cat.sort();
    eprintln!("[*] {n} data-held code pointers not yet functions, {added} added");
}

// ---------------------------------------------------------------- prepare_module, reachable_filter

const PROLOGUES: [&[u8]; 15] = [
    b"\x55\x8b\xec", b"\x8b\xff\x55", b"\x6a\xff\x68", b"\x83\xec", b"\x81\xec", b"\x56", b"\x57", b"\x53", b"\x8b\x44\x24", b"\x8b\x4c\x24",
    b"\x8b\x54\x24", b"\x6a", b"\x68", b"\x33\xc0", b"\xb8",
];

fn py_index(img: &[u8], i: i64) -> u8 {
    let i = if i < 0 { img.len() as i64 + i } else { i };
    img[i as usize]
}

fn looks_like_function(img: &[u8], rva: i64) -> bool {
    let head = &img[(rva as usize).min(img.len())..((rva + 3) as usize).min(img.len())];
    let before = if rva != 0 { py_index(img, rva - 1) } else { 0 };
    if matches!(before, 0xCC | 0x90 | 0xC3) {
        return PROLOGUES.iter().any(|p| head.starts_with(p)) || before != 0xC3;
    }
    if rva >= 3 && img[(rva - 3) as usize] == 0xC2 {
        return PROLOGUES.iter().any(|p| head.starts_with(p));
    }
    head.starts_with(b"\x55\x8b\xec") || head.starts_with(b"\x8b\xff\x55")
}

/// prepare_module.py: (analysis copy bytes, seeds as JSON)
pub fn prepare_module(src: &Pe, base: u32) -> (Vec<u8>, Value) {
    let old = src.image_base;
    let diff = base.wrapping_sub(old);
    let mut data = src.data.clone();
    for (rva, ty) in src.relocs() {
        match ty {
            0 => {}
            3 => {
                if let Some(o) = src.rva_to_offset(rva) {
                    if o + 4 <= data.len() {
                        let v = u32le(&data, o).wrapping_add(diff);
                        data[o..o + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
            t => panic!("prepare_module: relocation type {t} not handled"),
        }
    }
    // pefile's relocate_image moves every import's address, and its write() stores that
    // into the import thunk it parsed (ImportData.address -> struct_table.AddressOfData)
    for (_dll, imps) in src.import_thunks() {
        for (_n, _o, slot, thunk_off) in imps {
            data[thunk_off..thunk_off + 4].copy_from_slice(&slot.wrapping_add(diff).to_le_bytes());
        }
    }
    let opt = u32le(&data, 0x3c) as usize + 24;
    data[opt + 28..opt + 32].copy_from_slice(&base.to_le_bytes());

    let pe = Pe::parse(data.clone());
    let code: Vec<(u32, u32)> = exec_ranges(&pe);
    let in_code = |va: u32| code.iter().any(|&(lo, hi)| lo <= va && va < hi);
    let mut seeds: Vec<Value> = vec![json!({"address": base + pe.entry_rva, "note": "entry"})];
    for (name, ord, rva) in pe.exports() {
        let n = name.unwrap_or_else(|| format!("#{ord}"));
        seeds.push(json!({"address": base + rva, "note": format!("export {n}")}));
    }
    let image = pe.mapped_image();
    let mut pointers = BTreeSet::new();
    for (rva, ty) in pe.relocs() {
        if ty != 3 {
            continue;
        }
        let v = dword_py(&image, rva as i64);
        if in_code(v) && looks_like_function(&image, v as i64 - base as i64) {
            pointers.insert(v);
        }
    }
    for p in &pointers {
        seeds.push(json!({"address": p, "note": "relocated code pointer"}));
    }
    eprintln!("[*] base {old:#x} -> {base:#x}, {} seeds ({} code pointers)", seeds.len(), pointers.len());
    (data, Value::Array(seeds))
}

/// reachable_filter.py: the module code the exe can reach
pub fn reachable_filter(exe: &Pe, module: &Pe, module_name: &str, cat: &Catalog, jt: &[(u32, String)]) -> Catalog {
    let base = module.image_base;
    let img = module.mapped_image();
    let code = exec_ranges(module);
    let in_code = |va: u32| code.iter().any(|&(lo, hi)| lo <= va && va < hi);
    let dword = |va: u32| dword_py(&img, va as i64 - base as i64);

    // owners of each (start, end): Python resets the list whenever a new distinct block
    // (same range, other successors) first appears
    let by_addr: FxMap<u32, usize> = cat.funcs.iter().enumerate().map(|(i, f)| (f.address, i)).collect();
    let mut owners: FxMap<(u32, u32), Vec<u32>> = FxMap::default();
    let mut seen_block = vec![false; cat.blocks.len()];
    for f in &cat.funcs {
        for &bi in &f.blocks {
            let b = &cat.blocks[bi as usize];
            if !seen_block[bi as usize] {
                seen_block[bi as usize] = true;
                owners.insert((b.start, b.end), Vec::new());
            }
            owners.get_mut(&(b.start, b.end)).unwrap().push(f.address);
        }
    }
    let mut pages: FxMap<u32, Vec<(u32, u32, (u32, u32))>> = FxMap::default();
    for &(s, e) in owners.keys() {
        for pg in (s >> 12)..=((e.wrapping_sub(1)) >> 12) {
            pages.entry(pg).or_default().push((s, e, (s, e)));
        }
    }
    let holder = |va: u32| -> BTreeSet<u32> {
        let mut out = BTreeSet::new();
        if let Some(v) = pages.get(&(va >> 12)) {
            for &(s, e, k) in v {
                if s <= va && va < e {
                    out.extend(owners[&k].iter().copied());
                }
            }
        }
        out
    };
    let llf = |va: u32| looks_like_function(&img, va as i64 - base as i64);
    let mut relocs: Vec<u32> = module.relocs().into_iter().filter(|r| r.1 == 3).map(|r| base + r.0).collect();
    relocs.sort_unstable();
    let data_relocs: FxSet<u32> = relocs.iter().copied().filter(|&r| !in_code(r)).collect();

    let name_l = module_name.to_lowercase();
    let mut wanted_names: FxSet<String> = FxSet::default();
    let mut wanted_ords: FxSet<u32> = FxSet::default();
    for (dll, imps) in exe.import_thunks() {
        if dll.to_lowercase() != name_l {
            continue;
        }
        for (n, ord, _slot, _off) in imps {
            match n {
                Some(n) => {
                    wanted_names.insert(n);
                }
                None => {
                    wanted_ords.insert(ord);
                }
            }
        }
    }
    let mut roots: BTreeSet<u32> = BTreeSet::new();
    roots.insert(base + module.entry_rva);
    for (name, ord, rva) in module.exports() {
        if name.as_ref().map_or(false, |n| wanted_names.contains(n)) || wanted_ords.contains(&ord) {
            roots.insert(base + rva);
        }
    }
    for &r in &relocs {
        let v = dword(r);
        if by_addr.contains_key(&v) && llf(v) {
            roots.insert(v);
        }
    }
    eprintln!("[*] {} imports from {}, {} roots", wanted_names.len() + wanted_ords.len(), name_l, roots.len());
    let pointer_targets = |va: u32| -> Vec<u32> {
        let mut out = Vec::new();
        if in_code(va) {
            if by_addr.contains_key(&va) && llf(va) {
                out.push(va);
            }
            return out;
        }
        let mut p = va;
        while data_relocs.contains(&p) {
            let t = dword(p);
            if by_addr.contains_key(&t) && llf(t) {
                out.push(t);
            }
            p = p.wrapping_add(4);
        }
        out
    };
    let mut cases: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for (a, s) in jt {
        let site = u32::from_str_radix(s.rsplit(" via ").next().unwrap(), 16).unwrap();
        cases.entry(site).or_default().insert(*a);
    }
    let case_sites: Vec<u32> = cases.keys().copied().collect();

    let mut kept: FxSet<u32> = FxSet::default();
    let mut todo: Vec<u32> = roots.iter().copied().filter(|r| by_addr.contains_key(r)).collect();
    while let Some(a) = todo.pop() {
        if !kept.insert(a) {
            continue;
        }
        let f = &cat.funcs[by_addr[&a]];
        let own: FxSet<u32> = f.blocks.iter().map(|&b| cat.blocks[b as usize].start).collect();
        let mut nxt: BTreeSet<u32> = f.calls_to.iter().chain(f.jump_targets.iter()).copied().collect();
        for &bi in &f.blocks {
            let b = &cat.blocks[bi as usize];
            nxt.extend(b.succ.iter().copied());
            let mut i = relocs.partition_point(|&r| r < b.start);
            while i < relocs.len() && relocs[i] < b.end {
                nxt.extend(pointer_targets(dword(relocs[i])));
                i += 1;
            }
            let mut i = case_sites.partition_point(|&r| r < b.start);
            while i < case_sites.len() && case_sites[i] < b.end {
                nxt.extend(cases[&case_sites[i]].iter().copied());
                i += 1;
            }
        }
        for t in nxt {
            if own.contains(&t) || kept.contains(&t) {
                continue;
            }
            if by_addr.contains_key(&t) {
                todo.push(t);
            } else {
                todo.extend(holder(t));
            }
        }
    }
    let mut out = Catalog::new(cat.head.clone());
    for f in &cat.funcs {
        if kept.contains(&f.address) {
            let mut g = f.clone();
            g.blocks = f.blocks.iter().map(|&b| out.intern(cat.blocks[b as usize].clone())).collect();
            out.funcs.push(g);
        }
    }
    let size: i64 = out.funcs.iter().map(|f| f.size).sum();
    eprintln!("[*] kept {} of {} functions ({} bytes of code)", out.funcs.len(), cat.funcs.len(), size);
    out
}

pub fn write_bytes(path: &str, b: &[u8]) {
    if let Some(p) = Path::new(path).parent() {
        let _ = fs::create_dir_all(p);
    }
    fs::write(path, b).unwrap_or_else(|e| panic!("{path}: {e}"));
}

pub fn write_value(path: &str, v: &Value, indent: Option<usize>) {
    write_json(path, v, indent)
}

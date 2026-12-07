//! PE32 headers: what pcrecomp's pe_analyze.py and the port's scripts read through pefile.

use std::fs;

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_offset: u32,
    pub raw_size: u32,
    pub characteristics: u32,
}

impl Section {
    /// pe_analyze.Section.is_code: IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE
    pub fn is_code(&self) -> bool {
        self.characteristics & 0x2000_0020 != 0
    }
    pub fn effective_size(&self) -> u32 {
        let m = self.virtual_size.max(self.raw_size);
        if m != 0 { m } else { self.raw_size }
    }
    pub fn va_end(&self) -> u32 {
        self.virtual_address + self.effective_size()
    }
}

pub struct Pe {
    pub data: Vec<u8>,
    pub image_base: u32,
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub sections: Vec<Section>,
    pub code_start: u32,
    pub code_end: u32,
    pub dirs: Vec<(u32, u32)>,
}

fn u16_at(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

impl Pe {
    pub fn load(path: &str) -> Pe {
        let data = fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        Pe::parse(data)
    }

    pub fn parse(data: Vec<u8>) -> Pe {
        let pe = u32_at(&data, 0x3c) as usize;
        assert_eq!(&data[pe..pe + 4], b"PE\0\0", "not a PE file");
        let coff = pe + 4;
        let nsec = u16_at(&data, coff + 2) as usize;
        let opt_size = u16_at(&data, coff + 16) as usize;
        let opt = coff + 20;
        assert_eq!(u16_at(&data, opt), 0x10b, "not PE32");
        let entry_rva = u32_at(&data, opt + 16);
        let image_base = u32_at(&data, opt + 28);
        let size_of_image = u32_at(&data, opt + 56);
        let size_of_headers = u32_at(&data, opt + 60);
        let ndirs = u32_at(&data, opt + 92) as usize;
        let mut dirs = Vec::new();
        for k in 0..ndirs.min(16) {
            dirs.push((u32_at(&data, opt + 96 + 8 * k), u32_at(&data, opt + 100 + 8 * k)));
        }
        let mut sections = Vec::new();
        let sh = opt + opt_size;
        for k in 0..nsec {
            let o = sh + 40 * k;
            let raw = &data[o..o + 8];
            let end = raw.iter().rposition(|&b| b != 0).map(|p| p + 1).unwrap_or(0);
            let name: String = raw[..end].iter().map(|&b| if b < 0x80 { b as char } else { '\u{FFFD}' }).collect();
            sections.push(Section {
                name,
                virtual_size: u32_at(&data, o + 8),
                virtual_address: u32_at(&data, o + 12),
                raw_size: u32_at(&data, o + 16),
                raw_offset: u32_at(&data, o + 20),
                characteristics: u32_at(&data, o + 36),
            });
        }
        let mut p = Pe { data, image_base, entry_rva, size_of_image, size_of_headers, sections, code_start: 0, code_end: 0, dirs };
        p.code_range();
        p
    }

    /// pe_analyze._code_range: the run of adjacent code sections holding the entry point.
    fn code_range(&mut self) {
        let code: Vec<&Section> = self
            .sections
            .iter()
            .filter(|s| s.is_code() && !matches!(s.name.as_str(), ".bind" | ".rsrc" | ".reloc"))
            .collect();
        if code.is_empty() {
            return;
        }
        let mut ordered: Vec<&Section> = self.sections.iter().collect();
        ordered.sort_by_key(|s| s.virtual_address); // stable, like sorted()
        let mut runs: Vec<Vec<&Section>> = Vec::new();
        let mut cur: Vec<&Section> = Vec::new();
        for s in ordered {
            if code.iter().any(|c| *c == s) {
                cur.push(s);
            } else if !cur.is_empty() {
                runs.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            runs.push(cur);
        }
        let ep = self.entry_rva;
        let mut pick: Option<&Vec<&Section>> = None;
        for r in &runs {
            if r[0].virtual_address <= ep && ep < r[r.len() - 1].va_end() {
                pick = Some(r);
            }
        }
        let pick = match pick {
            Some(p) => p,
            None => {
                // max() keeps the first of equal keys
                let mut best = &runs[0];
                for r in &runs[1..] {
                    if r[r.len() - 1].va_end() - r[0].virtual_address > best[best.len() - 1].va_end() - best[0].virtual_address {
                        best = r;
                    }
                }
                best
            }
        };
        self.code_start = self.image_base + pick[0].virtual_address;
        self.code_end = self.image_base + pick[pick.len() - 1].va_end();
    }

    /// pefile's base relocations: (rva, type) of every entry, in file order.
    pub fn relocs(&self) -> Vec<(u32, u8)> {
        let mut out = Vec::new();
        let (rva, size) = match self.dirs.get(5) {
            Some(&d) if d.0 != 0 => d,
            _ => return out,
        };
        let mut p = rva;
        let end = rva + size;
        while p + 8 <= end {
            let off = match self.rva_to_offset(p) {
                Some(o) => o,
                None => break,
            };
            let page = u32_at(&self.data, off);
            let bsize = u32_at(&self.data, off + 4);
            if bsize < 8 {
                break;
            }
            let n = (bsize - 8) / 2;
            for k in 0..n as usize {
                let e = u16_at(&self.data, off + 8 + 2 * k);
                out.push((page + (e & 0xfff) as u32, (e >> 12) as u8));
            }
            p += bsize;
        }
        out
    }

    /// pefile's get_memory_mapped_image() (pefile 2024.8.26).
    pub fn mapped_image(&self) -> Vec<u8> {
        let d = &self.data;
        let coff = u32_at(d, 0x3c) as usize + 4;
        let nsec = u16_at(d, coff + 2) as usize;
        let opt = coff + 20;
        let section_table_end = opt + u16_at(d, coff + 16) as usize + 40 * nsec;
        let file_align = u32_at(d, opt + 36);
        let sect_align = u32_at(d, opt + 32);
        let lowest = self.sections.iter().filter(|s| s.raw_offset > 0).map(|s| (s.raw_offset & !0x1FF) as usize).min();
        let hdr = match lowest {
            Some(l) if l != 0 && l >= section_table_end => l,
            _ => section_table_end,
        };
        let mut out: Vec<u8> = d[..hdr.min(d.len())].to_vec();
        for s in &self.sections {
            if s.virtual_size == 0 && s.raw_size == 0 {
                continue;
            }
            let srd = s.raw_size as usize;
            let prd = (s.raw_offset & !0x1FF) as usize;
            let sa = if sect_align < 0x1000 { file_align } else { sect_align };
            let va_adj = if sa != 0 && s.virtual_address % sa != 0 { sa * (s.virtual_address / sa) } else { s.virtual_address } as usize;
            if srd > d.len() || prd > d.len() || srd + prd > d.len() || va_adj >= 0x1000_0000 {
                continue;
            }
            if va_adj > out.len() {
                out.resize(va_adj, 0);
            } else if va_adj < out.len() {
                out.truncate(va_adj);
            }
            let start = prd;
            let mut end = prd + srd;
            let cap = s.raw_offset as usize + srd;
            if end > cap {
                end = cap;
            }
            if start < end && start < d.len() {
                out.extend_from_slice(&d[start..end.min(d.len())]);
            }
        }
        out
    }

    fn cstr_at_rva(&self, rva: u32) -> Option<String> {
        let o = self.rva_to_offset(rva)?;
        let end = self.data[o..].iter().position(|&b| b == 0).map(|p| o + p).unwrap_or(self.data.len());
        Some(self.data[o..end].iter().map(|&b| if b < 0x80 { b as char } else { '\u{FFFD}' }).collect())
    }

    /// pe_analyze.build_iat_map: IAT slot VA -> (dll, name or "ordinal_N"), from the import directory.
    pub fn iat_map(&self) -> std::collections::BTreeMap<u32, (String, String)> {
        let mut out = std::collections::BTreeMap::new();
        let (rva, _) = match self.dirs.get(1) {
            Some(&d) if d.0 != 0 => d,
            _ => return out,
        };
        let mut p = rva;
        loop {
            let o = match self.rva_to_offset(p) {
                Some(o) if o + 20 <= self.data.len() => o,
                _ => break,
            };
            let desc: Vec<u32> = (0..5).map(|k| u32_at(&self.data, o + 4 * k)).collect();
            if desc.iter().all(|&v| v == 0) {
                break;
            }
            let (oft, name_rva, ft) = (desc[0], desc[3], desc[4]);
            let dll = self.cstr_at_rva(name_rva).unwrap_or_default();
            let table = if oft != 0 { oft } else { ft };
            let mut idx = 0u32;
            // pefile drops a whole descriptor when a by-name entry's hint/name RVA cannot be read
            // ("Invalid entries, aborting parsing"): prepare_module's copy has such entries.
            let mut entries: Vec<(u32, String)> = Vec::new();
            let mut invalid = false;
            loop {
                let to = match self.rva_to_offset(table + 4 * idx) {
                    Some(t) if t + 4 <= self.data.len() => t,
                    _ => break,
                };
                let v = u32_at(&self.data, to);
                if v == 0 {
                    break;
                }
                let name = if v & 0x8000_0000 != 0 {
                    // pefile names a few system DLLs' ordinals itself (ordlookup); pe_analyze the rest
                    crate::ordlookup::ord_name(&dll.to_ascii_lowercase(), v & 0xFFFF).unwrap_or_else(|| format!("ordinal_{}", v & 0xFFFF))
                } else {
                    let hint = v & 0x7FFF_FFFF;
                    if self.rva_to_offset(hint).is_none() && hint as usize >= self.data.len() {
                        invalid = true;
                        break;
                    }
                    self.cstr_at_rva(v + 2).unwrap_or_default()
                };
                entries.push((self.image_base + ft + 4 * idx, name));
                idx += 1;
            }
            if !invalid {
                for (slot, name) in entries {
                    out.insert(slot, (dll.clone(), name));
                }
            }
            p += 20;
        }
        out
    }

    pub fn u32_rva(&self, rva: u32) -> Option<u32> {
        let o = self.rva_to_offset(rva)?;
        if o + 4 > self.data.len() {
            return None;
        }
        Some(u32_at(&self.data, o))
    }

    /// pefile's DIRECTORY_ENTRY_EXPORT.symbols, in its order: (name, ordinal, rva)
    pub fn exports(&self) -> Vec<(Option<String>, u32, u32)> {
        let mut out = Vec::new();
        let rva = match self.dirs.first() {
            Some(&d) if d.0 != 0 => d.0,
            _ => return out,
        };
        let g = |o: u32| self.u32_rva(rva + o).unwrap_or(0);
        let (base, nfunc, nname, afunc, aname, aord) = (g(16), g(20), g(24), g(28), g(32), g(36));
        let mut ordinals = std::collections::BTreeSet::new();
        for i in 0..nname {
            let ord = match self.rva_to_offset(aord + 2 * i) {
                Some(o) => u16_at(&self.data, o) as u32,
                None => continue,
            };
            let addr = self.u32_rva(afunc + 4 * ord).unwrap_or(0);
            if addr == 0 {
                continue;
            }
            let name = self.u32_rva(aname + 4 * i).and_then(|n| self.cstr_at_rva(n));
            out.push((name, base + ord, addr));
            ordinals.insert(base + ord);
        }
        for idx in 0..nfunc {
            if ordinals.contains(&(idx + base)) {
                continue;
            }
            let addr = self.u32_rva(afunc + 4 * idx).unwrap_or(0);
            if addr == 0 {
                continue;
            }
            out.push((None, base + idx, addr));
        }
        out
    }

    /// Import descriptors as pefile parses them: (dll, [(name or None, ordinal, slot VA, thunk file offset)])
    pub fn import_thunks(&self) -> Vec<(String, Vec<(Option<String>, u32, u32, usize)>)> {
        let mut out = Vec::new();
        let (rva, _) = match self.dirs.get(1) {
            Some(&d) if d.0 != 0 => d,
            _ => return out,
        };
        let mut p = rva;
        loop {
            let o = match self.rva_to_offset(p) {
                Some(o) if o + 20 <= self.data.len() => o,
                _ => break,
            };
            let desc: Vec<u32> = (0..5).map(|k| u32_at(&self.data, o + 4 * k)).collect();
            if desc.iter().all(|&v| v == 0) {
                break;
            }
            let (oft, name_rva, ft) = (desc[0], desc[3], desc[4]);
            let dll = self.cstr_at_rva(name_rva).unwrap_or_default();
            let table = if oft != 0 { oft } else { ft };
            let mut v = Vec::new();
            let mut idx = 0u32;
            while let Some(to) = self.rva_to_offset(table + 4 * idx) {
                let e = u32_at(&self.data, to);
                if e == 0 {
                    break;
                }
                if e & 0x8000_0000 != 0 {
                    v.push((None, e & 0xFFFF, self.image_base + ft + 4 * idx, to));
                } else {
                    v.push((self.cstr_at_rva(e + 2), 0, self.image_base + ft + 4 * idx, to));
                }
                idx += 1;
            }
            out.push((dll, v));
            p += 20;
        }
        out
    }

    pub fn rva_to_offset(&self, rva: u32) -> Option<usize> {
        for s in &self.sections {
            let size = s.virtual_size.max(s.raw_size);
            if s.virtual_address <= rva && rva < s.virtual_address + size {
                if rva - s.virtual_address >= s.raw_size {
                    return None;
                }
                return Some((s.raw_offset + rva - s.virtual_address) as usize);
            }
        }
        if rva < self.size_of_headers {
            return Some(rva as usize);
        }
        None
    }
}

/// Why this exe cannot be lifted, if it cannot: not an x86 PE32, or a protected copy. The lift reads the game's own
/// code, so a copy whose code a DRM wrapper or packer encrypts or moves would give garbage; such copies are refused
/// (removing the protection is not this tool's business). Signs: a wrapper's section name, the entry point outside
/// the first code section, or a first code section that is empty or reads as encrypted (entropy over 7.2 bits a
/// byte; FlatOut 2's own .text is 6.6, encrypted or compressed code is 7.8 or more).
pub fn check_liftable(d: &[u8]) -> Result<(), String> {
    let get16 = |o: usize| d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let get32 = |o: usize| d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let bad = || "not a Windows x86 program (PE32)".to_string();
    if d.get(0..2) != Some(b"MZ") {
        return Err(bad());
    }
    let pe = get32(0x3c).ok_or_else(bad)? as usize;
    if d.get(pe..pe + 4) != Some(b"PE\0\0") || get16(pe + 4) != Some(0x14c) || get16(pe + 24) != Some(0x10b) {
        return Err(bad());
    }
    let nsec = get16(pe + 6).ok_or_else(bad)? as usize;
    let opt_size = get16(pe + 20).ok_or_else(bad)? as usize;
    let entry = get32(pe + 24 + 16).ok_or_else(bad)?;
    const WRAPPERS: [&str; 16] = [
        ".bind", ".securom", ".sforce", ".sforce3", ".svkp", ".themida", ".winlice", "UPX0", "UPX1", ".aspack", ".adata",
        ".enigma1", ".vmp0", ".vmp1", ".petite", ".pec2",
    ];
    let mut first_code: Option<(String, u32, u32, usize, usize)> = None;
    for i in 0..nsec {
        let o = pe + 24 + opt_size + i * 40;
        let raw = d.get(o..o + 40).ok_or_else(bad)?;
        let name = String::from_utf8_lossy(&raw[..8]).trim_end_matches('\0').to_string();
        if WRAPPERS.iter().any(|w| w.eq_ignore_ascii_case(&name)) {
            return Err(format!("protected copy (section {name}): use an unprotected FlatOut2.exe (GOG, Zoom or the 1.2 patch)"));
        }
        let (vs, va, rs, ro) = (get32(o + 8).unwrap(), get32(o + 12).unwrap(), get32(o + 16).unwrap(), get32(o + 20).unwrap());
        let ch = get32(o + 36).unwrap();
        if first_code.is_none() && ch & 0x2000_0020 != 0 {
            first_code = Some((name, va, vs.max(rs), ro as usize, rs as usize));
        }
    }
    let (name, va, size, ro, rs) = first_code.ok_or_else(|| "no code section".to_string())?;
    if entry < va || entry >= va + size {
        return Err(format!("protected or packed copy (entry point {entry:#x} outside {name}): use an unprotected FlatOut2.exe (GOG, Zoom or the 1.2 patch)"));
    }
    let code = d.get(ro..ro + rs).unwrap_or(&[]);
    if code.is_empty() {
        return Err(format!("protected or packed copy ({name} has no code in the file): use an unprotected FlatOut2.exe"));
    }
    let mut n = [0u64; 256];
    for &b in code {
        n[b as usize] += 1;
    }
    let len = code.len() as f64;
    let h: f64 = n.iter().filter(|&&k| k > 0).map(|&k| { let p = k as f64 / len; -p * p.log2() }).sum();
    if h > 7.2 {
        return Err(format!("protected or packed copy ({name} reads as encrypted, {h:.2} bits a byte): use an unprotected FlatOut2.exe"));
    }
    Ok(())
}

/// FlatOut2.exe builds the port is made for, by a 64-bit FNV-1a hash of the first code section's bytes in the file.
/// The port's runtime overrides and config/*.txt name functions of this code by address, so another build would
/// compile but not run. 1.2 (v2.1.0.9): the Zoom Platform and GOG releases share this code (all 593 pages compared).
const KNOWN_CODE: [(u64, &str); 1] = [(0x6db5_4343_b7c2_8d79, "1.2 (v2.1.0.9)")];

/// Ok(build name) when the exe's code is a build the port knows; FO2_ANY_EXE=1 lets another through.
pub fn check_build(d: &[u8]) -> Result<&'static str, String> {
    let get16 = |o: usize| d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0) as usize;
    let get32 = |o: usize| d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0) as usize;
    let pe = get32(0x3c);
    let o = pe + 24 + get16(pe + 20); // first section header
    let code = d.get(get32(o + 20)..get32(o + 20) + get32(o + 16)).unwrap_or(&[]);
    let h = code.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    if let Some((_, name)) = KNOWN_CODE.iter().find(|(k, _)| *k == h) {
        return Ok(name);
    }
    if std::env::var("FO2_ANY_EXE").as_deref() == Ok("1") {
        eprintln!("FO2_ANY_EXE=1: code hash {h:016x} is not a known build, lifting it anyway");
        return Ok("unknown build (FO2_ANY_EXE=1)");
    }
    Err(format!("another build of the game (code hash {h:016x}): the port needs FlatOut 2 version 1.2 (v2.1.0.9), such as the GOG or Zoom Platform release"))
}

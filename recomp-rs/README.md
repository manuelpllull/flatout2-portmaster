# fo2recomp

The FlatOut 2 lift pipeline in Rust, so it runs on a 1 GB handheld at first launch. It turns the
player's `FlatOut2.exe` and `d3dx9_30.dll` into the generated C that the port compiles. Nothing
derived from the game is shipped or committed.

Every stage writes the same bytes as the Python it replaces. That is checked stage by stage against
frozen Python outputs (`work/tools/rs_stage_test.sh`, `rs_tables_test.sh`), and for the whole tree
(`work/tools/rs_pipeline_test.sh`: 63 generated files plus 2 headers).

| Command | Replaces |
|---|---|
| `fo2recomp pipeline --exe E --dll D --work W --gen G --headers H --config C [--keep]` | `work/tools/e2e.ps1` (every stage below, in one process) |
| `fo2recomp seeds <exe> <dir>` | pcrecomp `cpp/vtable_scan.py`, `cpp/rtti.py`, `scripts/reloc_seeds.py` |
| `fo2recomp merge <dir>` | `scripts/merge_seeds.py` |
| `fo2recomp catalog <exe> <seeds.json> <catalog.json>` | `scripts/run_lift.py catalog` (pcrecomp `disasm32.py`) |
| `fo2recomp jt <exe> <catalog> <out>` | `scripts/jump_table_seeds.py` |
| `fo2recomp sled <exe> <catalog>` / `rescue <exe> <catalog>` | `scripts/sled_seeds.py`, `scripts/data_pointer_rescue.py` |
| `fo2recomp prepare <dll> <base> <copy> <seeds>` | `scripts/prepare_module.py` |
| `fo2recomp filter <exe> <module> <catalog> <out>` | `scripts/reachable_filter.py` |
| `fo2recomp lift <exe> <catalog> <outdir> [--prefix P] [--config C]` | `scripts/run_lift.py lift` (pcrecomp `lift32.py`, `simd32.py`) |
| `fo2recomp lw <gen> <x87_float.txt>` | `scripts/lw/lw.ps1` (`analyze.py`, `annotate.py`, `x87float.py`) |
| `fo2recomp exe-profile` / `text-tables` | `scripts/make_exe_profile.py`, `scripts/make_text_tables.py` |

Lines are written with LF, as the Python writes them on Linux. On Windows, `lw`'s Python rewrites
files with CRLF.

PC timings (Ryzen 5800X, WSL), whole lift: 31 s and a 297 MB peak with Rust, against about 18 minutes
and a 601 MB peak with Python. These are not measured on the R36S yet.

Build: `cargo build --release` (Rust 1.100). Cross-building for aarch64 needs a C cross compiler for
capstone.

## Credits and licenses

- pcrecomp by sp00nz (MIT): `disasm32`, `lift32`, `simd32`, `vtable_scan`, `rtti`, `pe_analyze` are
  ported from it.
- The FlatOut 2 port's scripts (MIT, badcats72), and the NFSU2 port's `lw` and lift driver they come
  from (MIT).
- `vendor/capstone-sys`: capstone-rs's capstone-sys 0.18 (MIT) with the capstone 5.0.7 C source
  (BSD-3-Clause), taken from the Burnout 3 port (burnout3-portmaster/xrecomp, MIT). Its Rust port of
  xboxrecomp is the model for this one.
- `src/ordlookup.rs`: pefile's ordinal name tables (pefile, MIT, Ero Carrera).

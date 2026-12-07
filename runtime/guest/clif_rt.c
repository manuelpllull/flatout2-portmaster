// The runtime side of the Cranelift backend (fo2recomp lift --clif, recomp-rs/src/clifgen.rs): the CPU-state
// offsets that backend compiles against, and the few helpers its code calls. Built with the guest flags
// (arm64_guest.h force-included), like the lifted C, so the helpers expand the same macros the C uses.
#include <stddef.h>
#include <string.h>
#include "recomp_types.h"

#ifdef RECOMP_TLS_STRUCT
// clifgen.rs OFF_*: a change in RecompCpu must fail here, not corrupt guest state
_Static_assert(offsetof(RecompCpu, r_eax) == 0 && offsetof(RecompCpu, r_ecx) == 4 && offsetof(RecompCpu, r_edx) == 8 &&
               offsetof(RecompCpu, r_ebx) == 12 && offsetof(RecompCpu, r_esp) == 16 && offsetof(RecompCpu, r_esi) == 20 &&
               offsetof(RecompCpu, r_edi) == 24 && offsetof(RecompCpu, r_ebp) == 28, "clifgen.rs OFF_REG");
_Static_assert(offsetof(RecompCpu, flag_k) == 32 && offsetof(RecompCpu, flag_a) == 36 && offsetof(RecompCpu, flag_b) == 40 &&
               offsetof(RecompCpu, flag_cf) == 44, "clifgen.rs OFF_FK/FA/FB/CF");
_Static_assert(offsetof(RecompCpu, fs_base) == 52 && offsetof(RecompCpu, gs_base) == 56 && offsetof(RecompCpu, icall_va) == 60,
               "clifgen.rs OFF_FS/GS/ICALL_VA");
_Static_assert(offsetof(RecompCpu, clif_backedges) == 4248, "clifgen.rs OFF_BACKEDGES");
_Static_assert(offsetof(RecompCpu, fp_top) == 64 && offsetof(RecompCpu, fp_sp) == 68 && offsetof(RecompCpu, fpu_cw) == 72 &&
               offsetof(RecompCpu, st_win) == 152 && offsetof(RecompCpu, st_i64_win) == 2200, "clifgen.rs OFF_FP_*/OFF_ST_*");
#endif
_Static_assert(FK_CMP == 1 && FK_ADD == 2 && FK_TEST == 3 && FK_INC == 6 && FK_DEC == 7 && FK_EFLAGS == 8, "clifgen.rs FK_*");
_Static_assert(CC_E == 0 && CC_NP == 15, "clifgen.rs cond_code");

// a condition at a join point: the C reads recomp_cond_cf there too
int clif_rt_cond(uint32_t kind, uint32_t a, uint32_t b, int cc, uint32_t cf) {
    return recomp_cond_cf(kind, a, b, cc, cf);
}

// NFS_ICALL_RESOLVE's slow path for a site whose entry 0 missed; ic: the site's two cache entries
recomp_func_t clif_rt_resolve(uint32_t va, uint64_t *ic) {
    const uint64_t e = __atomic_load_n(&ic[0], __ATOMIC_RELAXED);
    const uint64_t e1 = __atomic_load_n(&ic[1], __ATOMIC_RELAXED);
    if ((uint32_t)(e1 >> 32) == va && (uint32_t)e1 != 0) return (recomp_func_t)(uintptr_t)(uint32_t)e1;
    recomp_func_t fn = recomp_lookup_manual(va);
    if (!fn) {
        fn = recomp_lookup(va);
        if (!fn) fn = recomp_lookup_cacheable(va);
        if (fn && ((uintptr_t)fn >> 32) == 0) {
            __atomic_store_n(&ic[1], e, __ATOMIC_RELAXED);
            __atomic_store_n(&ic[0], ((uint64_t)va << 32) | (uint32_t)(uintptr_t)fn, __ATOMIC_RELAXED);
        }
    }
    if (!fn) fn = recomp_lookup_import(va);
    return fn;
}

// RECOMP_MISS for an indirect call (kind 0) or tail jump (kind 1) nothing resolved
void clif_rt_miss(int kind, uint32_t va) {
    RECOMP_MISS(kind ? "ITAIL" : "ICALL", va);
}

// FO2_CLIF_DUAL builds (diagnostics): which functions run their Cranelift code. FO2_CLIF unset or "all": all;
// "none": none; otherwise comma-separated hex VA ranges "lo-hi" (hi excluded) or single VAs.
#include <stdlib.h>
#include <stdio.h>
int clif_rt_on(uint32_t va) {
    static int n = -1;
    static uint32_t lo[64], hi[64];
    if (n < 0) {
        const char *e = getenv("FO2_CLIF");
        int k = 0;
        if (!e || !strcmp(e, "all")) { lo[0] = 0; hi[0] = 0xFFFFFFFFu; k = 1; }
        else if (strcmp(e, "none")) {
            const char *p = e;
            while (*p && k < 64) {
                char *q;
                lo[k] = (uint32_t)strtoul(p, &q, 16);
                hi[k] = (*q == '-') ? (uint32_t)strtoul(q + 1, &q, 16) : lo[k] + 1;
                ++k;
                p = (*q == ',') ? q + 1 : q;
                if (q == p && *p) break;
            }
        }
        fprintf(stderr, "[clif] FO2_CLIF=%s: %d ranges\n", e ? e : "(unset)", k);
        n = k;
    }
    for (int i = 0; i < n; ++i) if (va >= lo[i] && va < hi[i]) return 1;
    return 0;
}

// RECOMP_BACKEDGE's yield (the registers are already in g_cpu)
void clif_rt_yield(void) {
#ifdef RECOMP_TLS_STRUCT
    g_cpu.clif_backedges = 0;
#endif
    if (recomp_yield_hook) recomp_yield_hook();
}

// lift_group's RECOMP_GROUP_SEL(): the entry a merged group's wrapper named (read and cleared)
int clif_rt_grp_sel(void) {
    return (int)RECOMP_GROUP_SEL();
}

// rep stosw / rep stosd: the C's MEMSET16 / MEMSET32
void clif_rt_memset16(void *dst, uint32_t v, uint32_t n) { MEMSET16(dst, (uint16_t)v, n); }
void clif_rt_memset32(void *dst, uint32_t v, uint32_t n) { MEMSET32(dst, v, n); }

// The x87 stage (clifgen.rs, local window scheme): NFS_LW_OUT's rare path, and fld/fstp xword
void clif_rt_recentre(void) { fp_window_recentre(); }
double clif_rt_ld80(const uint8_t *p) { return fp_ld80(p); }
void clif_rt_st80(uint8_t *p, double v) { fp_st80(p, v); }

"""Check the jemalloc branch examples against a trusted debug build.

In a disposable checkout of the book's revision, run
    CFLAGS='-O0 -g3' ./autogen.sh --disable-cxx --disable-shared --with-jemalloc-prefix=probe_
    make -j4 lib/libjemalloc.a
Then pass that checkout to this script. Requires Linux, GCC and GDB.
"""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib


PROBE = r"""
#include <jemalloc/jemalloc.h>
#include <stdio.h>
#include <stdbool.h>
#include <string.h>

volatile int phase;

static int allocations(void) {
    bool enabled;
    size_t len = sizeof(enabled);
    if (probe_mallctl("opt.tcache", &enabled, &len, NULL, 0)) return 1;
    printf("opt.tcache=%d\n", enabled);
    if (enabled) {
        phase = -1;
        if (probe_mallctl("thread.tcache.flush", NULL, NULL, NULL, 0)) return 2;
        phase = 0;
    }
    for (phase = 1; phase <= 2; phase++) {
        void *p = probe_malloc(64);
        if (!p) return 3;
        probe_free(p);
    }
    phase = 0;
    return 0;
}

static int slab_reuse(void) {
    unsigned arena;
    size_t len = sizeof(arena);
    if (probe_mallctl("arenas.create", &arena, &len, NULL, 0)) return 4;
    int flags = MALLOCX_ARENA(arena) | MALLOCX_TCACHE_NONE;
    phase = 3;
    void *first = probe_mallocx(64, flags);
    if (!first) return 5;
    phase = 4;
    void *second = probe_mallocx(64, flags);
    if (!second || first == second) return 6;
    phase = 0;
    probe_dallocx(second, MALLOCX_TCACHE_NONE);
    probe_dallocx(first, MALLOCX_TCACHE_NONE);
    puts("slab_reuse=ok");
    return 0;
}

static int decay(bool change_after_free) {
    unsigned arena;
    size_t len = sizeof(arena);
    if (probe_mallctl("arenas.create", &arena, &len, NULL, 0)) return 4;
    char name[96];
    snprintf(name, sizeof(name), "arena.%u.dirty_decay_ms", arena);
    ssize_t ms = 0;
    len = sizeof(ms);
    if (probe_mallctl(name, &ms, &len, NULL, 0)) return 9;
    printf("dirty_decay_ms=%zd\n", ms);
    char muzzy[96];
    snprintf(muzzy, sizeof(muzzy), "arena.%u.muzzy_decay_ms", arena);
    len = sizeof(ms);
    if (probe_mallctl(muzzy, &ms, &len, NULL, 0)) return 10;
    printf("muzzy_decay_ms=%zd\n", ms);
    ms = 0;
    void *p = probe_mallocx(64, MALLOCX_ARENA(arena) | MALLOCX_TCACHE_NONE);
    if (!p) return 5;
    phase = 1;
    probe_dallocx(p, MALLOCX_TCACHE_NONE);
    if (change_after_free) {
        phase = 2;
        if (probe_mallctl(name, NULL, NULL, &ms, sizeof(ms))) return 6;
    }
    phase = 0;
    uint64_t epoch = 1;
    len = sizeof(epoch);
    if (probe_mallctl("epoch", &epoch, &len, &epoch, len)) return 7;
    for (int k = 0; k < 2; k++) {
        size_t pages;
        len = sizeof(pages);
        const char *stat = k ? "pmuzzy" : "pdirty";
        snprintf(name, sizeof(name), "stats.arenas.%u.%s", arena, stat);
        if (probe_mallctl(name, &pages, &len, NULL, 0)) return 8;
        printf("%s=%zu\n", stat, pages);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "slab")) return slab_reuse();
    return argc == 1 ? allocations() : decay(argc == 2);
}
"""


def run(root, tmp):
    source = tmp / "probe.c"
    binary = tmp / "probe"
    source.write_text(PROBE)
    subprocess.run(["gcc", "-g", "-O0", "-I", root / "include", source,
                    root / "lib/libjemalloc.a", "-lm", "-pthread", "-o", binary],
                   check=True, timeout=60)
    # Always-inlined functions may have no standalone symbol. Break at
    # their pinned call sites and check that free actually took the success arm.
    def sites(path, prefix):
        return [f"{path.name}:{i}" for i, line in enumerate(path.read_text().splitlines(), 1)
                if line.strip().startswith(prefix)]

    header = root / "include/jemalloc/internal/jemalloc_internal_inlines_c.h"
    allocator = root / "src/jemalloc.c"
    returns = sites(header, "fastpath_success_finish(tsd,")
    free_fallback = sites(allocator, "free_default(ptr);")
    if len(free_fallback) != 1:
        raise RuntimeError(f"Unexpected je_free sites: {free_fallback}")
    cached = sites(allocator, "if (!cache_bin_dalloc_easy(bin, ptr))")
    success = sites(allocator, "*tsd_thread_deallocatedp_get(tsd) = deallocated_after;")
    if (len(returns), len(cached), len(success)) != (2, 1, 1):
        raise RuntimeError(f"Unexpected inline sites: {returns}, {cached}, {success}")
    observed = ["probe_mallctl", "je_ctl_byname", "thread_tcache_flush_ctl", "je_tcache_flush",
                "arena_slab_reg_alloc_batch", "arena_slab_reg_alloc",
                "probe_malloc", "probe_free", "je_tcache_alloc_small_hard",
                "je_arena_cache_bin_fill_small", "je_arena_malloc_hard", "arena_malloc_small",
                "arena_dalloc_no_tcache", "je_arena_dalloc_small", "je_arena_handle_deferred_work",
                "arena_decay_dirty", "pac_decay_stashed",
                "je_extent_purge_lazy_wrapper", "je_extent_dalloc_wrapper"]
    points = {symbol: symbol for symbol in observed}
    points.update(dict.fromkeys(returns, "fastpath_success_finish"))
    points["free_fastpath"] = "free_fastpath"
    points[free_fallback[0]] = "free_default"
    points[cached[0]] = "cache_bin_dalloc_easy"
    points[success[0]] = "cached_free_success"
    arena = root / "src/arena.c"
    def slab_call(caller):
        body = arena.read_text().splitlines()
        start, = [i for i, line in enumerate(body) if line.startswith(caller + "(")]
        end = body.index("}", start)
        line, = [i for i in range(start, end)
                 if body[i].strip().startswith("return arena_slab_reg_alloc(bin->slabcur,")]
        return f"{arena.name}:{line + 1}"

    fresh = slab_call("arena_bin_malloc_with_fresh_slab")
    existing = slab_call("arena_bin_malloc_no_fresh_slab")
    commands = tmp / "breakpoints"
    with commands.open("w") as out:
        for symbol, label in points.items():
            print(f'break {symbol} if phase != 0\ncommands\nsilent\n'
                  f'printf "hit %d {label}\\n", phase\ncontinue\nend', file=out)

        for location in (fresh, existing):
            print(f'break {location} if phase == 3 || phase == 4\ncommands\nsilent\n'
                  f'printf "hit %d {location}\\n", phase\ncontinue\nend', file=out)

    def verify(conf, expected, stats, args=""):
        env = dict(os.environ, PROBE_MALLOC_CONF=conf, DEBUGINFOD_URLS="", LC_ALL="C")
        result = subprocess.run(["gdb", "-nx", "-batch", "-x", commands,
                                 "-ex", f"run {args}", binary], env=env, timeout=45,
                                check=True, text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT)
        lines = result.stdout.splitlines()
        hits = [line[4:] for line in lines if line.startswith("hit ")]
        if (hits != expected or not set(stats).issubset(lines)
                or "Invalid conf" in result.stdout or "exited normally" not in result.stdout):
            raise AssertionError(f"{conf or 'default'}\n{result.stdout}")
        print("PASS", conf or "default", *stats, hits)

    profile = Path(__file__).resolve().parents[2] / "latte-agent-core/tests/fixtures/legacy_book.toml"
    groups = tomllib.loads(profile.read_text())["groups"]
    cases = {}
    for group in groups:
        for case in group.get("cases", []):
            key = case["case_id"]
            if key in cases:
                raise AssertionError(f"Duplicate experiment {key}")
            cases[key] = (group["compare"], case)

    def setup(key, compare, symbol, executed=True):
        actual, case = cases.pop(key)
        variable, conf = case["fixed"]["startup"].split("=", 1)
        if (actual != compare or variable != "MALLOC_CONF" or
                case["expected"] != {"symbol": symbol, "executed": executed}):
            raise AssertionError(case)
        return conf

    # Experiments sharing a process must agree on the exact initialization.
    enabled = {setup("warm_cache_hit", "imalloc_fastpath", "fastpath_success_finish"),
               setup("empty_cache_miss", "imalloc_fastpath", "fastpath_success_finish", False),
               setup("cache_refill", "arena_malloc", "arena_cache_bin_fill_small"),
               setup("cached_free", "je_free", "cache_bin_dalloc_easy")}
    disabled = {setup("cache_bypass", "arena_malloc", "arena_malloc_hard"),
                setup("uncached_free", "je_free", "arena_dalloc_no_tcache")}
    if enabled != {"tcache:true"} or disabled != {"tcache:false"}:
        raise AssertionError(f"Unexpected cache settings: {enabled}, {disabled}")
    cached_hits = ["-1 probe_mallctl", "-1 je_ctl_byname", "-1 thread_tcache_flush_ctl", "-1 je_tcache_flush",
                   "1 probe_malloc", "1 je_tcache_alloc_small_hard", "1 je_arena_cache_bin_fill_small",
                   "1 arena_slab_reg_alloc_batch", "1 probe_free", "1 free_fastpath", "1 cache_bin_dalloc_easy", "1 cached_free_success",
                   "2 probe_malloc", "2 fastpath_success_finish", "2 probe_free",
                   "2 free_fastpath", "2 cache_bin_dalloc_easy", "2 cached_free_success"]
    verify("", cached_hits, ["opt.tcache=1"])
    verify(enabled.pop(), cached_hits, ["opt.tcache=1"])
    verify(disabled.pop(), [f"{i} {s}" for i in (1, 2) for s in
           ("probe_malloc", "je_arena_malloc_hard", "arena_malloc_small",
            "arena_slab_reg_alloc", "probe_free",
            "free_fastpath", "free_default", "arena_dalloc_no_tcache",
            "je_arena_dalloc_small", "je_arena_handle_deferred_work")],
           ["opt.tcache=0"])
    verify("tcache:false", [
        "3 je_arena_malloc_hard", "3 arena_malloc_small", f"3 {fresh}", "3 arena_slab_reg_alloc",
        "4 je_arena_malloc_hard", "4 arena_malloc_small", f"4 {existing}", "4 arena_slab_reg_alloc",
    ], ["slab_reuse=ok"], "slab")
    # Setting the delay to zero after free purges existing dirty pages.
    # It does not retroactively enter the slab release's deferred-work branch.
    released = ["1 arena_dalloc_no_tcache", "1 je_arena_dalloc_small",
                "1 je_arena_handle_deferred_work"]
    verify(setup("disabled_decay", "arena_handle_deferred_work", "arena_decay_dirty", False), released,
           ["dirty_decay_ms=-1", "muzzy_decay_ms=0", "pdirty=1", "pmuzzy=0"], "decay keep")
    verify(setup("immediate_decay", "arena_handle_deferred_work", "arena_decay_dirty", True), released + [
        "1 arena_decay_dirty", "1 pac_decay_stashed", "1 je_extent_dalloc_wrapper"],
        ["dirty_decay_ms=0", "muzzy_decay_ms=0", "pdirty=0", "pmuzzy=0"], "decay keep")
    for key, ms, wrapper, pages in [("lazy_purge", -1, "extent_purge_lazy_wrapper", 1),
                                     ("forced_purge", 0, "extent_dalloc_wrapper", 0)]:
        conf = setup(key, "pac_decay_stashed", wrapper)
        verify(conf, released + ["2 probe_mallctl", "2 je_ctl_byname", "2 pac_decay_stashed", f"2 je_{wrapper}"],
               ["dirty_decay_ms=-1", f"muzzy_decay_ms={ms}", "pdirty=0", f"pmuzzy={pages}"], "decay")
    if cases:
        raise AssertionError(f"Untested experiments: {sorted(cases)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    with tempfile.TemporaryDirectory() as work:
        run(parser.parse_args().checkout.resolve(), Path(work))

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

volatile int phase;

static int allocations(void) {
    bool enabled;
    size_t len = sizeof(enabled);
    if (probe_mallctl("opt.tcache", &enabled, &len, NULL, 0)) return 1;
    printf("opt.tcache=%d\n", enabled);
    if (enabled && probe_mallctl("thread.tcache.flush", NULL, NULL, NULL, 0)) return 2;
    for (phase = 1; phase <= 2; phase++) {
        void *p = probe_malloc(64);
        if (!p) return 3;
        probe_free(p);
    }
    phase = 0;
    return 0;
}

static int decay(void) {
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
    if (probe_mallctl(name, NULL, NULL, &ms, sizeof(ms))) return 6;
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
    return argc == 1 ? allocations() : decay();
}
"""


def run(root, tmp):
    source = tmp / "probe.c"
    binary = tmp / "probe"
    source.write_text(PROBE)
    subprocess.run(["gcc", "-g", "-O0", "-I", root / "include", source,
                    root / "lib/libjemalloc.a", "-lm", "-pthread", "-o", binary],
                   check=True, timeout=60)
    header = root / "include/jemalloc/internal/jemalloc_internal_inlines_c.h"
    returns = [f"{header.name}:{i+1}" for i, line in enumerate(header.read_text().splitlines(), 1)
               if line.strip().startswith("fastpath_success_finish(tsd,")]
    if not returns:
        raise RuntimeError("Could not locate fast path return sites")
    commands = tmp / "breakpoints"
    with commands.open("w") as out:
        for symbol in ["probe_malloc", "probe_free", "je_tcache_alloc_small_hard",
                       "je_arena_cache_bin_fill_small", "arena_malloc_small",
                       "je_arena_dalloc_small", "pac_decay_stashed", "je_extent_purge_lazy_wrapper",
                       "je_extent_dalloc_wrapper", *returns]:
            label = "fast_return" if symbol in returns else symbol
            print(f'break {symbol} if phase != 0\ncommands\nsilent\n'
                  f'printf "hit %d {label}\\n", phase\ncontinue\nend', file=out)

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

    verify("", ["1 probe_malloc", "1 je_tcache_alloc_small_hard", "1 je_arena_cache_bin_fill_small",
                "1 probe_free", "2 probe_malloc", "2 fast_return", "2 probe_free"], ["opt.tcache=1"])
    verify("tcache:false", [f"{i} {s}" for i in (1, 2) for s in
           ("probe_malloc", "arena_malloc_small", "probe_free", "je_arena_dalloc_small")],
           ["opt.tcache=0"])
    profile = Path(__file__).resolve().parents[2] / "config/code2book/jemalloc.toml"
    groups = tomllib.loads(profile.read_text())["groups"]
    decay = next(group for group in groups if group.get("compare") == "pac_decay_stashed")
    cases = {case["case_id"]: case for case in decay["cases"]}
    for key, ms, wrapper, pages in [("lazy_purge", -1, "extent_purge_lazy_wrapper", 1),
                                     ("forced_purge", 0, "extent_dalloc_wrapper", 0)]:
        case = cases[key]
        variable, conf = case["fixed"]["startup"].split("=", 1)
        if variable != "MALLOC_CONF" or case["expected"] != {"symbol": wrapper, "executed": True}:
            raise AssertionError(case)
        verify(conf, ["1 je_arena_dalloc_small", "1 pac_decay_stashed", f"1 je_{wrapper}"],
               ["dirty_decay_ms=-1", f"muzzy_decay_ms={ms}", "pdirty=0", f"pmuzzy={pages}"], "decay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    with tempfile.TemporaryDirectory() as work:
        run(parser.parse_args().checkout.resolve(), Path(work))

#!/bin/sh
set -eu
read -r size
sh autogen.sh --disable-shared --disable-doc --disable-stats >&2
make -j4 build_lib_static >&2
cat > experiment.c <<'C'
#include <stdio.h>
#include <stdlib.h>
#include "jemalloc/jemalloc.h"
int main(int argc, char **argv){
 size_t n = strtoul(argv[1],0,10);
 void *p = malloc(n);
 if(!p) return 1;
 printf("%zu\n", sallocx(p,0));
 free(p);
}
C
cc -Iinclude experiment.c lib/libjemalloc.a -lm -pthread -ldl -o experiment
MALLOC_CONF=tcache:false ./experiment "$size"

# SPDX-License-Identifier: GPL-2.0 OR MIT
#
#   make [KDIR=/lib/modules/<release>/build] [W=1] [C=1]
#
# Builds nvidia-dp-cec.ko for the kernel in KDIR (default: the running one).
# Clang-built kernels get LLVM=1 unless LLVM is set. Other kbuild variables
# (W=1, C=1, V=1, ...) pass through.

ifneq ($(KERNELRELEASE),)
obj-m := nvidia-dp-cec.o
ccflags-y := -I$(src)/../include/uapi
else
SRC := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))
KDIR ?= /lib/modules/$(shell uname -r)/build

ifeq ($(origin LLVM),undefined)
ifeq ($(shell sed -n 's/^CONFIG_CC_IS_CLANG=//p' $(KDIR)/.config 2>/dev/null),y)
KBUILD_ARGS += LLVM=1
endif
endif

.PHONY: all clean

all:
	$(MAKE) -C $(KDIR) M=$(SRC) $(KBUILD_ARGS) modules

clean:
	$(MAKE) -C $(KDIR) M=$(SRC) $(KBUILD_ARGS) clean
endif

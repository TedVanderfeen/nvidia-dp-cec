# SPDX-License-Identifier: GPL-2.0 OR MIT
#
#   make [KDIR=/lib/modules/<release>/build] [W=1] [RUSTC=<rustc>]
#
# Builds nvidia-dp-cec.ko for the kernel in KDIR (default: the running one).
# RUSTC defaults to the kernel's exact rustc build, found or fetched by
# tools/kernel-rustc.sh (tracker F18). Clang-built kernels get LLVM=1.
# Other kbuild variables (W=1, V=1, ...) pass through.

SRC := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))
KDIR ?= /lib/modules/$(shell uname -r)/build
KERNEL_RUSTC := $(SRC)/../tools/kernel-rustc.sh

ifeq ($(origin LLVM),undefined)
ifeq ($(shell sed -n 's/^CONFIG_CC_IS_CLANG=//p' $(KDIR)/.config 2>/dev/null),y)
KBUILD_ARGS += LLVM=1
endif
endif

.PHONY: all clean

all:
ifeq ($(origin RUSTC),command line)
	$(MAKE) -C $(KDIR) M=$(SRC) $(KBUILD_ARGS) modules
else
	@rustc=$$(sh $(KERNEL_RUSTC) $(KDIR)) && \
	echo "  RUSTC   $$rustc" && \
	$(MAKE) -C $(KDIR) M=$(SRC) $(KBUILD_ARGS) RUSTC=$$rustc modules
endif

clean:
	$(MAKE) -C $(KDIR) M=$(SRC) $(KBUILD_ARGS) clean

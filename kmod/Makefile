# SPDX-License-Identifier: GPL-2.0 OR MIT
ifneq ($(KERNELRELEASE),)
obj-m := nvidia-dp-cec.o
ccflags-y := -I$(src)/../include/uapi
else
KDIR ?= /lib/modules/$(shell uname -r)/build

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) modules

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean
endif

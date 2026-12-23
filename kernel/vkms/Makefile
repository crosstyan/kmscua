KDIR ?= /lib/modules/$(shell uname -r)/build
CC ?= /usr/bin/gcc

obj-m += drivers/gpu/drm/vkms/

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) CC=$(CC) HOSTCC=$(CC) CONFIG_DRM_VKMS=m modules

install:
	install -D -m 644 drivers/gpu/drm/vkms/vkms.ko /lib/modules/$(shell uname -r)/extra/vkms.ko
	depmod -a

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

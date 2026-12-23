#!/bin/sh
set -e
ver=${1:-$(uname -r | sed 's/-.*//')}
dir=$(dirname "$0")/drivers/gpu/drm/vkms
mkdir -p "$dir"
for f in Makefile vkms_drv.c vkms_drv.h vkms_plane.c vkms_output.c vkms_crtc.c vkms_composer.c vkms_writeback.c; do
  echo "$f"
  curl -sfL "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/plain/drivers/gpu/drm/vkms/$f?h=v$ver" -o "$dir/$f"
done

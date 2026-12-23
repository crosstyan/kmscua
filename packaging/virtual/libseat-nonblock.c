#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stddef.h>

struct libseat;
typedef int (*open_fn)(struct libseat *, const char *, int *);

int libseat_open_device(struct libseat *seat, const char *path, int *fd)
{
	static open_fn real;
	if (!real) {
		void *h = dlopen("libseat.so.1", RTLD_LAZY | RTLD_NOLOAD);
		if (!h)
			h = dlopen("libseat.so.1", RTLD_LAZY);
		real = h ? (open_fn)dlsym(h, "libseat_open_device") : NULL;
	}
	if (!real)
		return -1;
	int r = real(seat, path, fd);
	if (r >= 0 && fd && *fd >= 0) {
		int fl = fcntl(*fd, F_GETFL);
		if (fl >= 0)
			fcntl(*fd, F_SETFL, fl | O_NONBLOCK);
	}
	return r;
}

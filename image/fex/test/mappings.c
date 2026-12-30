/* Code run through one mapping of shared memory has to notice changes made through another one, however that
   became writable. .NET writes its JIT code like this. Checks smc-mirrors.patch. */
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/shm.h>
#include <unistd.h>
#define N 1000
#define SZ 65536
static int run(const char *name, int mode) {
  int fd = memfd_create("d", 0), bad = 0;
  ftruncate(fd, SZ);
  int id = shmget(IPC_PRIVATE, SZ, 0700);
  unsigned char code[6] = {0xb8, 0, 0, 0, 0, 0xc3}, *rx, *keep, *rw;
  rx =
      mode == 4 ? shmat(id, 0, SHM_EXEC | SHM_RDONLY) : mmap(0, SZ, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  keep = mmap(0, SZ, mode == 0 ? PROT_READ | PROT_WRITE : PROT_READ, MAP_SHARED, fd, 0);
  for (int i = 1; i <= N; i++) {
    int off = (i % 4) * 4096;
    memcpy(code + 1, &i, 4);
    switch (mode) {
    case 0:
      memcpy(keep + off, code, 6);
      break;
    case 1:
      rw = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, off);
      memcpy(rw, code, 6);
      munmap(rw, 4096);
      break;
    case 2:
      mprotect(keep + off, 4096, PROT_READ | PROT_WRITE);
      memcpy(keep + off, code, 6);
      mprotect(keep + off, 4096, PROT_READ);
      break;
    case 3:
      rw = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, off);
      rw = mremap(rw, 4096, 8192, MREMAP_MAYMOVE);
      memcpy(rw, code, 6);
      munmap(rw, 8192);
      break;
    case 4:
      rw = shmat(id, 0, 0);
      memcpy(rw + off, code, 6);
      shmdt(rw);
      break;
    }
    if (((int (*)(void))(rx + off))() != i)
      bad++;
  }
  shmctl(id, IPC_RMID, 0);
  printf("%s %s: %d of %d stale\n", bad ? "BAD" : "OK ", name, bad, N);
  fflush(stdout);
  return !!bad;
}
int main(void) {
  return run("existing view", 0) | run("mmap", 1) | run("mprotect", 2) | run("mremap", 3) | run("shmat", 4);
}

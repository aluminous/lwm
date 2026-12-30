/* Threads that change their own code while signals keep arriving. FEX faults on each change, and must not
   fault again in its own handler because a signal is held. Checks signal-safepoints.patch. */
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
static volatile long seen, n, bad;
static volatile int stop;
static void h(int s, siginfo_t *i, void *u) {
  seen++;
}
static void *f(void *a) {
  unsigned char *c = mmap(0, 4096, 7, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  c[0] = 0xb8;
  c[5] = 0xc3;
  for (int i = 0; !stop; i++, n++) {
    memcpy(c + 1, &i, 4);
    if (((int (*)(void))c)() != i)
      bad++;
  }
  return 0;
}
int main(void) {
  struct sigaction s;
  memset(&s, 0, sizeof s);
  s.sa_sigaction = h;
  s.sa_flags = SA_SIGINFO | SA_RESTART;
  sigaction(SIGUSR1, &s, 0);
  sigaction(SIGUSR2, &s, 0);
  pthread_t w[3];
  for (int i = 0; i < 3; i++)
    pthread_create(w + i, 0, f, 0);
  struct timespec t = {0, 10000};
  for (int i = 0; i < 150000; i++) {
    pthread_kill(w[i % 3], i & 1 ? SIGUSR1 : SIGUSR2);
    nanosleep(&t, 0);
  }
  stop = 1;
  for (int i = 0; i < 3; i++)
    pthread_join(w[i], 0);
  printf("%s code changes under signals: %ld changes, %ld signals, %ld wrong\n", bad ? "BAD" : "OK ", n, seen,
         bad);
  return !!bad;
}

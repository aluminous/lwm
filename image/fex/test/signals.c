/* What signal handlers see and change in the interrupted program has to be exact: moving values in registers
   as a garbage collector does, injecting a call as Go does, and interrupting a blocking syscall. Checks
   signal-safepoints.patch. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>
static volatile long seen, skipped;
static volatile int stop;
extern char top[], end_[];
static long bad, moved;
/* 1: tight loop keeps r12==r13 and flags/regs consistent at every instruction boundary of the loop head;
   the handler moves the "object" pointer in r12/r13, as a moving GC does. */
static void h1(int s, siginfo_t *i, void *u) {
  greg_t *g = ((ucontext_t *)u)->uc_mcontext.gregs;
  if (g[REG_RIP] >= (long)top && g[REG_RIP] < (long)end_) {
    if (g[REG_R12] != g[REG_R13] && g[REG_RIP] == (long)top)
      bad++;
    if (g[REG_R12] == g[REG_R13]) {
      g[REG_R12] += 1000;
      g[REG_R13] += 1000;
      g[REG_R14] += 1000;
      seen++;
    } else
      skipped++;
  } else
    skipped++;
}
/* 2: the handler injects a call by pushing RIP and changing it, as Go's preemption does */
extern char inj[];
static volatile long injected;
__asm__(".text\ninj: pushfq; push %rax; lock incq injected(%rip); pop %rax; popfq; ret\n");
static void h2(int s, siginfo_t *i, void *u) {
  greg_t *g = ((ucontext_t *)u)->uc_mcontext.gregs;
  if (g[REG_RIP] >= (long)top && g[REG_RIP] < (long)end_) {
    g[REG_RSP] -= 8;
    *(long *)g[REG_RSP] = g[REG_RIP];
    g[REG_RIP] = (long)inj;
    seen++;
  } else
    skipped++;
}
static void h3(int s) {
  seen++;
}
static pthread_t w;
static void *loop(void *a) {
  long n = 0, m = 0, o = 0, c = 0, sum = 0;
  while (!stop) {
    register long r12 __asm__("r12") = 0, r13 __asm__("r13") = 0, r14 __asm__("r14") = 0;
    long k = 20000, x = 0;
    __asm__ volatile("sub $128,%%rsp\n.globl top\ntop: inc %0\n inc %1\n add $3,%4\n cmp %0,%1\n jne 9f\n "
                     "dec %3\n jnz top\n.globl end_\nend_: jmp 8f\n9: incq bad_mid(%%rip)\n8: add $128,%%rsp"
                     : "+r"(r12), "+r"(r13), "+r"(r14), "+r"(k), "+r"(x)::"cc", "memory");
    if (r12 != r13 || x != 60000 || k || r12 != 20000 + r14)
      bad++;
    moved += r14;
  }
  return 0;
}
long bad_mid;
static void act(void *f, int fl) {
  struct sigaction s;
  memset(&s, 0, sizeof s);
  s.sa_sigaction = f;
  s.sa_flags = fl;
  sigaction(SIGUSR1, &s, 0);
}
static int run(const char *n, void *f) {
  seen = skipped = bad = bad_mid = stop = moved = 0;
  act(f, SA_SIGINFO | SA_RESTART);
  pthread_create(&w, 0, loop, 0);
  struct timespec t = {0, 30000};
  for (int i = 0; i < 60000; i++) {
    pthread_kill(w, SIGUSR1);
    nanosleep(&t, 0);
  }
  stop = 1;
  pthread_join(w, 0);
  long b = bad + bad_mid;
  if (f == h2 && injected != seen)
    b++;
  if (f == h1 && moved != seen * 1000) {
    printf("  %ld of %ld changes took effect\n", moved / 1000, seen);
    b++;
  }
  printf("%s %s: %ld handled, %ld elsewhere, %ld wrong\n", b || !seen ? "BAD" : "OK ", n, seen, skipped, b);
  fflush(stdout);
  return b || !seen;
}
/* 3: a signal sent just before a blocking read has to interrupt it */
static volatile int go_;
static int p[2];
static void *rd(void *a) {
  char c;
  while (!stop) {
    while (!go_ && !stop)
      ;
    go_ = 0;
    read(p[0], &c, 1);
    __atomic_add_fetch(&skipped, 1, 5);
  }
  return 0;
}
static int wake(void) {
  seen = skipped = stop = 0;
  act(h3, 0);
  pipe(p);
  pthread_create(&w, 0, rd, 0);
  long late = 0, n = 3000;
  for (int i = 0; i < n; i++) {
    long before = skipped;
    go_ = 1;
    usleep(i % 50 + 200);
    pthread_kill(w, SIGUSR1);
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    while (skipped == before) {
      clock_gettime(CLOCK_MONOTONIC, &b);
      if (b.tv_sec - a.tv_sec >= 2) {
        late++;
        pthread_kill(w, SIGUSR1);
        a = b;
      }
    }
  }
  stop = 1;
  pthread_kill(w, SIGUSR1);
  pthread_join(w, 0);
  printf("%s wake a blocked read: %ld of %ld lost\n", late ? "BAD" : "OK ", late, n);
  return !!late;
}
int main(void) {
  int r = run("change registers", h1);
  r |= run("inject a call", h2);
  return r | wake();
}

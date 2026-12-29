// SPDX-License-Identifier: GPL-2.0-only
/*
 * Checks lwm_tso. One thread writes x then y, another reads y then x; seeing
 * the new y with the old x is impossible under TSO and common without it.
 * Runs a pair with TSO and a pair without at the same time, so it also shows
 * that threads don't affect each other.
 *
 *	gcc -O2 -pthread litmus.c -o litmus && ./litmus [ROUNDS]
 *
 * Exits 0 if only the pair without TSO saw reordering, 1 if TSO is missing or
 * broken, 2 if nothing was reordered at all (run more rounds).
 */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>

#define PR_GET_MEM_MODEL 0x6d4d444c
#define PR_SET_MEM_MODEL 0x4d4d444c
#define N 4096

struct pair {
	/* far apart, so that x and y never share a cache line */
	struct { int x; char p[508]; int y; char q[508]; } v[N];
	pthread_barrier_t barrier;
	long rounds, reordered;
	int tso, failed;
};

static void *writer(void *arg)
{
	struct pair *p = arg;

	for (long r = 0; r < p->rounds; r++) {
		pthread_barrier_wait(&p->barrier);
		for (int i = 0; i < N; i++)
			asm volatile("str %w2, [%0]\n str %w2, [%1]"
				     :: "r"(&p->v[i].x), "r"(&p->v[i * 7 % N].y), "r"(1) : "memory");
		pthread_barrier_wait(&p->barrier);
	}
	return NULL;
}

static void *reader(void *arg)
{
	struct pair *p = arg;

	if (p->tso && prctl(PR_GET_MEM_MODEL, 0, 0, 0, 0) != 1)
		p->failed = 1;	/* clone() didn't pass it on */
	for (long r = 0; r < p->rounds; r++) {
		pthread_barrier_wait(&p->barrier);
		for (int i = N - 1; i >= 0; i--) {
			int x, y;

			asm volatile("ldr %w0, [%2]\n ldr %w1, [%3]"
				     : "=&r"(y), "=&r"(x)
				     : "r"(&p->v[i * 7 % N].y), "r"(&p->v[i].x) : "memory");
			p->reordered += y && !x;
		}
		pthread_barrier_wait(&p->barrier);
		for (int i = 0; i < N; i++)
			p->v[i].x = p->v[i].y = 0;
	}
	return NULL;
}

static void *run(void *arg)
{
	struct pair *p = arg;
	pthread_t w, r;

	if (p->tso && prctl(PR_SET_MEM_MODEL, 1, 0, 0, 0)) {
		perror("PR_SET_MEM_MODEL");
		p->failed = 1;
		return NULL;
	}
	pthread_barrier_init(&p->barrier, NULL, 2);
	pthread_create(&w, NULL, writer, p);
	pthread_create(&r, NULL, reader, p);
	pthread_join(w, NULL);
	pthread_join(r, NULL);
	return NULL;
}

int main(int argc, char **argv)
{
	long rounds = argc > 1 ? atol(argv[1]) : 2000;
	static struct pair pairs[2];
	pthread_t t[2];

	for (int i = 0; i < 2; i++) {
		pairs[i].rounds = rounds;
		pairs[i].tso = i;
		pthread_create(&t[i], NULL, run, &pairs[i]);
	}
	for (int i = 0; i < 2; i++)
		pthread_join(t[i], NULL);
	printf("reordered: %ld without TSO, %ld with, of %ld each%s\n",
	       pairs[0].reordered, pairs[1].reordered, rounds * N,
	       pairs[1].failed ? " (TSO unavailable)" : "");
	if (pairs[1].failed || pairs[1].reordered)
		return 1;
	return pairs[0].reordered ? 0 : 2;
}

/* Calls isolatedlib.zaka, built with --threads isolated, from four threads at
   once: each thread counts from the start value on globals of its own, and
   the main thread keeps its own count beside them. */
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include "isolatedlib.h"

static void *worker(void *arg)
{
    int64_t *last = arg;
    for (int i = 0; i < 1000; i++)
    {
        if (bump(1, last) != 0) return NULL;
    }
    return NULL;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    int64_t mine = 0;
    bump(5, &mine);
    pthread_t threads[4];
    int64_t last[4] = {0};
    for (int i = 0; i < 4; i++) pthread_create(&threads[i], NULL, worker, &last[i]);
    for (int i = 0; i < 4; i++) pthread_join(threads[i], NULL);
    for (int i = 0; i < 4; i++) printf("thread %lld\n", (long long)last[i]);
    bump(5, &mine);
    printf("main %lld\n", (long long)mine);
    return 0;
}

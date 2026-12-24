// Only delay an exact disposable fixture directory or its migration WAL.
// No application switches or production hooks are required.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
#include <errno.h>

static int match_dir(int fd) {
    char path[96], resolved[PATH_MAX];
    const char *expected = getenv("WD_TEST_DIRECTORY");
    if (!expected || fd<0) return 0;
    snprintf(path,sizeof path,"/proc/self/fd/%d",fd);
    ssize_t length = readlink(path,resolved,sizeof resolved-1);
    if (length<=0) return 0;
    resolved[length] = 0;
    return !strcmp(resolved,expected);
}
static void mark(const char *stage) {
    const char *file = getenv("WD_TEST_LOG");
    if (!file) return;
    int fd = open(file,O_WRONLY|O_APPEND|O_CLOEXEC|O_NOFOLLOW);
    if (fd<0) return;
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    dprintf(fd,"%s %ld %d %ld\n", stage, (long)now.tv_sec*1000000L+now.tv_nsec/1000L,
            getpid(),syscall(SYS_gettid));
    close(fd);
}
static _Thread_local int published;
static _Thread_local int migration;
static _Thread_local int injected;
static void delay(const char *stage) {
    const char *mode=getenv("WD_TEST_DELAY_STAGE");
    const char *text=getenv("WD_TEST_DELAY");
    if (!mode || !text || injected || strcmp(mode,stage)) return;
    int seconds=atoi(text);
    if (seconds!=2 && seconds!=10) return;
    injected=1;
    mark("start");
    struct timespec remain={.tv_sec=seconds,.tv_nsec=0};
    while(nanosleep(&remain,&remain)&&errno==EINTR) {}
    mark("end");
}
int renameat2(int oldfd, const char *oldname, int newfd, const char *newname,unsigned int flags) {
    int (*real_rename)(int,const char*,int,const char*,unsigned int)=dlsym(RTLD_NEXT,"renameat2");
    int fixture=!strcmp(newname,"SessionFixture") && match_dir(newfd) && flags==RENAME_NOREPLACE;
    if (fixture) delay("rename");
    int result=real_rename(oldfd,oldname,newfd,newname,flags);
    if (fixture && !result) {published=1;mark("published");}
    if (!result && !strncmp(newname,"library-v1-",11) && getenv("WD_TEST_MIGRATION")) {
        migration=1;
        mark("backup");
    }
    return result;
}
ssize_t pwrite64(int fd, const void *buffer, size_t size, off64_t pos) {
    ssize_t (*real_write)(int,const void*,size_t,off64_t)=dlsym(RTLD_NEXT,"pwrite64");
    ssize_t n=real_write(fd,buffer,size,pos);
    // A WAL frame was partially written after the v1 copy became durable.
    // Crash before the transaction's final frame or sync.
    if (migration && pos>0 && n>0 && match_dir(fd)) delay("migrate");
    return n;
}
int fsync(int fd) {
    int (*real_sync)(int)=dlsym(RTLD_NEXT,"fsync");
    if (match_dir(fd)) {
        if (published) {
            published=0;
            delay("sync");
        } else {
            delay("recover");
        }
    }
    return real_sync(fd);
}

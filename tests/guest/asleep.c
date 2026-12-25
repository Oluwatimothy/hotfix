/* asleep pipe|vfork : has a task sleep inside a function that is about to be replaced, and checks that it comes out of
 * its sleep as if nothing had been. asleep new pipe|vfork : whether the new code is what runs. */
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static double now(void){ struct timespec t; clock_gettime(CLOCK_MONOTONIC,&t); return t.tv_sec+t.tv_nsec/1e9; }
int main(int c, char **a){
	if(!strcmp(a[1],"new")){
		if(!strcmp(a[2],"pipe")){ int p[2]; char b[4242]; pipe(p); write(p[1],"x",1); long r=read(p[0],b,4242); puts(r<0&&errno==EDOM?"new":r==1?"old":"WRONG"); return 0; }
		signal(63,SIG_IGN); long r=syscall(SYS_clone,63UL,0,0,0,0); if(r==0)_exit(0); if(r>0){ waitpid(r,0,__WALL); puts("old"); } else puts(errno==EDOM?"new":"WRONG"); return 0;
	}
	double secs=atof(a[2]), from=now();
	if(!strcmp(a[1],"pipe")){ int p[2]; char b[16]; pipe(p); if(!fork()){ close(p[0]); usleep(secs*1e6); write(p[1],"hello",5); _exit(0);} close(p[1]);
		errno=0; long r=read(p[0],b,16); printf("reader: %s after %.2f s, %ld bytes\n",r==5&&!memcmp(b,"hello",5)?"right":strerror(errno),now()-from,r); wait(0); return r!=5; }
	pid_t p=vfork(); if(!p){ struct timespec t={secs,0}; syscall(SYS_nanosleep,&t,0); _exit(7);} int s; waitpid(p,&s,0);
	printf("parent: %s after %.2f s\n",WIFEXITED(s)&&WEXITSTATUS(s)==7?"right":"WRONG",now()-from); return 0;
}

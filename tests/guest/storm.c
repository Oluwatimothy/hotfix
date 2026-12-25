/* storm SECONDS THREADS [FIX]: calls the buggy path without stopping while it switches FIX off and on as fast as the engine answers. Every answer must
 * be one of the two right ones for its input: a good signature is always accepted, a corrupt one never is. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <pthread.h>
#include <time.h>
#include <sys/syscall.h>
#include "data.h"
struct pp { int key_id; unsigned in_len, out_or_in2_len, sp[7]; };
static long key; static volatile int stop; static long good, bad, cut_old, cut_new, wrong;
static long v(unsigned n, void *s){ struct pp p={key,sizeof dig,n,{0}}; errno=0; long r=syscall(SYS_keyctl,28,&p,"enc=pkcs1 hash=sha256",dig,s); return r==0?0:errno; }
static void *run(void *u){ char c[256]; memcpy(c,sig,256); c[9]^=1; long g=0,b=0,o=0,n=0,w=0;
 while(!stop){ long r; if((r=v(256,sig))==0)g++; else {w++; fprintf(stderr,"good: %ld\n",r);} if((r=v(256,c))!=0)b++; else {w++;fprintf(stderr,"corrupt accepted\n");}
  r=v(255,sig); if(r==0)o++; else if(r==EINVAL)n++; else {w++; fprintf(stderr,"cut: %ld\n",r);} }
 __sync_fetch_and_add(&good,g);__sync_fetch_and_add(&bad,b);__sync_fetch_and_add(&cut_old,o);__sync_fetch_and_add(&cut_new,n);__sync_fetch_and_add(&wrong,w); return 0; }

static int says(char *to, int most){ for(;;){ int f=open("/proc/hotfix",O_RDONLY); int n=read(f,to,most-1); close(f); if(n<0)return -1; to[n]=0; if(strncmp(to,"moving",6))return n; usleep(50);} }
static int cmp(const void*a,const void*b){ long x=*(long*)a,y=*(long*)b; return x<y?-1:x>y; }
int main(int c,char**a){ int secs=atoi(a[1]),n=atoi(a[2]); pthread_t t[1024]; key=syscall(SYS_add_key,"asymmetric","",c_der,(long)c_der_len,-2); if(key<0){perror("add_key");return 2;}
 for(int i=0;i<n;i++)pthread_create(t+i,0,run,0);
 static long ns[200000]; long switches=0,refused=0,odd=0,tries=0,walked=0; char b[8192],w[200]; struct timespec s,e; clock_gettime(CLOCK_MONOTONIC,&s);
 for(;;){ clock_gettime(CLOCK_MONOTONIC,&e); if(e.tv_sec-s.tv_sec>=secs)break; if(c<4){usleep(100000);continue;}
  int on=switches&1; int f=open("/proc/hotfix",O_WRONLY); int l=sprintf(w,"%c%s",on?'+':'-',a[3]); if(write(f,w,l)!=l){close(f);odd++;usleep(50);continue;} close(f);
  says(b,sizeof b); int r=99; long st=0,ta,wa,tr; sscanf(strstr(b,"last "),"last %d stopped_ns=%ld tasks=%ld walked=%ld tries=%ld",&r,&st,&ta,&wa,&tr);
  tries+=tr; walked+=wa; if(r==0){ if(switches<200000)ns[switches]=st; switches++; int now=strstr(b," on\nfunc")!=0; if(now!=on){odd++; fprintf(stderr,"asked %d is %d\n",on,now);} } else refused++; }
 stop=1; for(int i=0;i<n;i++)pthread_join(t[i],0);
 long m=switches<200000?switches:200000; qsort(ns,m,sizeof(long),cmp);
 printf("calls %ld good %ld corrupt-refused %ld cut-by-old %ld cut-by-new %ld WRONG %ld\n",good+bad+cut_old+cut_new+wrong,good,bad,cut_old,cut_new,wrong);
 if(m)printf("switches %ld refused %ld odd %ld tries/switch %.2f stopped us p50 %.0f p99 %.0f max %.0f\n",switches,refused,odd,(double)tries/(switches+refused),ns[m/2]/1e3,ns[m*99/100]/1e3,ns[m-1]/1e3);
 return wrong||odd; }

// Interactive-responsiveness probe: wake every 2 ms, do ~0.3 ms of work,
// record wakeup overshoot and work stretch. Prints percentiles in microseconds.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <string.h>
static double now_us(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec*1e6+t.tv_nsec/1e3;}
static int cmp(const void*a,const void*b){double x=*(double*)a,y=*(double*)b;return x<y?-1:x>y;}
int main(int argc,char**argv){
  double secs=argc>1?atof(argv[1]):60; const char*label=argc>2?argv[2]:"probe";
  size_t cap=(size_t)(secs*1000)+16, n=0; double*wake=malloc(cap*sizeof(double)),*work=malloc(cap*sizeof(double));
  double end=now_us()+secs*1e6; volatile double sink=0;
  // calibrate ~300us of work
  long iters=1000; for(;;){double a=now_us(); for(long i=0;i<iters;i++) sink+=i*0.5; double d=now_us()-a; if(d>300) break; iters*=2;}
  while(now_us()<end && n<cap){
    struct timespec req={0,2000000}; double a=now_us(); nanosleep(&req,NULL); double b=now_us();
    for(long i=0;i<iters;i++) sink+=i*0.5; double c=now_us();
    wake[n]=(b-a)-2000.0; work[n]=c-b; n++;
  }
  qsort(wake,n,sizeof(double),cmp); qsort(work,n,sizeof(double),cmp);
  long over10=0,over50=0; for(size_t i=0;i<n;i++){ if(wake[i]>10000) over10++; if(wake[i]>50000) over50++; }
  #define P(arr,p) arr[(size_t)((n-1)*(p))]
  printf("%s n=%zu wake_us p50=%.0f p90=%.0f p99=%.0f p999=%.0f max=%.0f gt10ms=%ld gt50ms=%ld | work_us(base~%.0f) p50=%.0f p99=%.0f max=%.0f\n",
    label,n,P(wake,.5),P(wake,.9),P(wake,.99),P(wake,.999),wake[n-1],over10,over50,work[0],P(work,.5),P(work,.99),work[n-1]);
  return 0;
}

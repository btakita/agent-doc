#!/usr/bin/env python3
"""Sample IDE scheduling delay from /proc schedstat over a window (`#buildcgroupidle`).

usage: ide-schedstat.py <ide-pid> <seconds> <label>
Reports, for the AWT EDT thread and for all IDE threads: runqueue wait per
timeslice (ms) and total wait. Also PSI cpu/memory deltas and swap-in pages.
"""
import os, sys, time
pid, secs, label = int(sys.argv[1]), float(sys.argv[2]), sys.argv[3]

def threads():
    out = {}
    for tid in os.listdir(f"/proc/{pid}/task"):
        try:
            comm = open(f"/proc/{pid}/task/{tid}/comm").read().strip()
            run, wait, slices = map(int, open(f"/proc/{pid}/task/{tid}/schedstat").read().split())
            out[tid] = (comm, run, wait, slices)
        except OSError:
            pass
    return out

def psi(kind):
    for line in open(f"/proc/pressure/{kind}"):
        if line.startswith("some"):
            return int(line.split("total=")[1])
def vm(key):
    for line in open("/proc/vmstat"):
        k, v = line.split()
        if k == key:
            return int(v)

a = threads(); pa = (psi("cpu"), psi("memory"), psi("io")); sa = vm("pswpin"); so = vm("pswpout")
la = os.getloadavg()[0]
time.sleep(secs)
b = threads(); pb = (psi("cpu"), psi("memory"), psi("io")); sb = vm("pswpin"); sob = vm("pswpout")
lb = os.getloadavg()[0]
edt_w = edt_s = all_w = all_s = 0
for tid, (comm, run, wait, slices) in b.items():
    if tid not in a:
        continue
    dw, ds = wait - a[tid][2], slices - a[tid][3]
    all_w += dw; all_s += ds
    if comm.startswith("AWT-EventQueue"):
        edt_w += dw; edt_s += ds
f = lambda w, s: (w / s / 1e6) if s else 0.0
print(f"{label} edt_wait_per_slice_ms={f(edt_w, edt_s):.3f} edt_wait_total_ms={edt_w/1e6:.0f} edt_slices={edt_s} "
      f"ide_wait_per_slice_ms={f(all_w, all_s):.3f} ide_wait_total_ms={all_w/1e6:.0f} "
      f"psi_some_ms cpu={(pb[0]-pa[0])/1e3:.0f} mem={(pb[1]-pa[1])/1e3:.0f} io={(pb[2]-pa[2])/1e3:.0f} "
      f"pswpin={sb-sa} pswpout={sob-so} load={la:.0f}->{lb:.0f}")

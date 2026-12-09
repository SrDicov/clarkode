import sys, os
raw = sys.argv[1:]
args=[]
for a in raw:
    if a.startswith("--target=") or a=="-Wl,--fix-cortex-a53-843419":
        continue
    args.append(a)
has_crt = any(a.endswith("self-contained/crt1.o") for a in args)
if has_crt:
    selfdir = next(a[:-len("crt1.o")] for a in args if a.endswith("crt1.o"))
    out=[]; skip=False
    for i,a in enumerate(args):
        if skip: skip=False; continue
        if a=="-lc": out.append(selfdir+"libc.a"); continue
        if a=="-lunwind": out.append(selfdir+"libunwind.a"); continue
        if a in ("unwind",):
            out.append(selfdir+"libunwind.a"); continue
        if a=="-l" and i+1<len(args) and args[i+1]=="c": out.append(selfdir+"libc.a"); skip=True; continue
        if a=="-l" and i+1<len(args) and args[i+1]=="unwind": out.append(selfdir+"libunwind.a"); skip=True; continue
        out.append(a)
    args=out
    args=["-nostdlib"]+[a for a in args if a!="-nostdlib"]
os.execvp("zig", ["zig","cc","-target","aarch64-linux-musl"]+args)

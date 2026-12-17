# Usage: python3 pairs.py MIRROR.git > pairs.json
# Finds the squashes on main, the review tip each one holds, and the recorded
# merges whose merge base the rule would change.
import json, os, subprocess, sys
os.chdir(sys.argv[1])
def g(*a,inp=None,ok=(0,)):
    r=subprocess.run(['git',*a],capture_output=True,text=True,input=inp,errors='replace')
    if r.returncode not in ok: raise Exception((a,r.returncode,r.stderr[:300]))
    return r.stdout
info={}
for l in g('log','--all','--format=%H\t%T\t%P\t%s').splitlines():
    h,t,p,s=l.split('\t',3); info[h]=(t,p.split(),s)
main=g('rev-list','--first-parent','main').split(); inmain=set(g('rev-list','main').split())
refs={l.split(' ')[1][11:]:l.split(' ')[0] for l in g('for-each-ref','--format=%(objectname) %(refname)','refs/heads').splitlines()}
anc={}
def hist(c):
    if c not in anc: anc[c]=set(g('rev-list',c).split())
    return anc[c]
def pid(a,b):
    d=subprocess.run(['git','diff',a,b],capture_output=True).stdout
    o=subprocess.run(['git','patch-id','--stable'],input=d,capture_output=True).stdout.split()
    return o[0].decode() if o else None
recent=main[:120]
bypid={}
for s in recent:
    if len(info[s][1])==1: bypid[pid(info[s][1][0],s)]=s
own=set()
for n,t in refs.items():
    if n.startswith('review/'): own|=set(g('rev-list',t,'--not','main').split())
held={} # S -> T
for t in own:
    mb=g('merge-base','--all',t,'main').split()
    for p in mb[:1]:
        x=pid(p,t)
        if x in bypid:
            s=bypid[x]
            # the latest such T
            if s not in held or held[s] in hist(t): held[s]=t
def best(cands):
    cands=set(cands);return [c for c in cands if not any(c!=d and c in hist(d) for d in cands)]
rows=[]
for m in sorted(own,key=lambda c:len(hist(c))):
    t,ps,s=info[m]
    if len(ps)!=2: continue
    a,b=ps
    today=g('merge-base','--all',a,b).split()
    def grow(c,other):
        st=set(hist(c));todo=True
        while todo:
            todo=False
            for S,T in held.items():
                if S in st and S not in hist(other) and T not in st: st|=hist(T);todo=True
        return st
    ga,gb=grow(a,b),grow(b,a)
    new=best(ga&gb)
    if set(new)==set(today): continue
    rows.append((m,a,b,today,new,t,s))
pairs = []
for S, T in held.items():
    pairs.append((S, T, g('rev-list', T, '--not', info[S][1][0]).split()[:1001]))
print(json.dumps(dict(pairs=pairs, merges=[r[0] for r in rows])))

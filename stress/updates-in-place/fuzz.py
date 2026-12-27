# Random methods that replace their receiver, in random places. The output of
# the unmodified compiler is the expected one. Half of the programs count the
# ends of their items. Where an item ends may differ, but each ends once.
import random,subprocess,sys,os,tempfile
from concurrent.futures import ThreadPoolExecutor
B,T,first,count=sys.argv[1],sys.argv[2],int(sys.argv[3]),int(sys.argv[4])
HEAD='''class Item { let n: Int }
struct In { let names: [String] = []; let marks: [Int: [Int]] = [:] }
struct Box { let a: [Int] = []; let b: [Item] = []; let c: In = In(); let d: [Int]? = nil; let n: Int = 0 }
class Shop { var box: Box }
actor Desk { var box: Box = Box() }
impl Desk {
'''
def show(v): return f'f"{{{v}.a!r}} {{{v}.b.map {{ i in i.n }}!r}} {{{v}.c.names!r}} {{sorted({v}.c.marks)!r}} {{{v}.d!r}} {{{v}.n}}"'
def gen(seed):
    r=random.Random(seed); peeks=r.random()<.5; names=[]; out=[]
    def ints(v,alt): return r.choice([f"{v}.appending(k)",f"{v} + [k, 1]",f"{v}.dropping(first: 1)" if 0 else f"{v}.appending({v}.count)",f"{v}.appending({alt}.count)"])
    def method(i):
        L=[]; w=lambda s,d=1:L.append("        "*0+"    "*(d+1)+s)
        fails=r.random()<.3
        vars_={"a":"self.a","b":"self.b","names":"self.c.names","marks":"self.c.marks","d":"self.d"}
        t=[0]
        def step(d,depth):
            if peeks and r.random()<.12: w('seen.peek()',d)
            k=r.randrange(9)
            if k==0:
                src=r.choice(["self.a",vars_["a"]]); t[0]+=1; w(f"let v{t[0]} = {ints(src,'self.a')}",d); 
                if depth==0: vars_["a"]=f"v{t[0]}"
            elif k==1 and depth==0:
                t[0]+=1; w(f"var v{t[0]} = {r.choice(['self.a',vars_['a']])}",d); v=f"v{t[0]}"
                w(f"for j in 0..<{r.randrange(4)} {{ {v} = {v}.appending(j + k) }}",d)
                w(f"if {v}.count > 0 {{ {v}[0] = {v}[0] + {r.choice(['k','self.a.count','self.n'])} }}",d); vars_["a"]=v
            elif k==2:
                t[0]+=1; w(f"let v{t[0]} = {r.choice(['self.b',vars_['b']])}.appending(Item(n: k))",d)
                if depth==0: vars_["b"]=f"v{t[0]}"
            elif k==3:
                t[0]+=1; w(f'let v{t[0]} = {r.choice(["self.c.names",vars_["names"]])}.appending(f"s{{k}}")',d)
                if depth==0: vars_["names"]=f"v{t[0]}"
            elif k==4 and depth==0:
                t[0]+=1; v=f"v{t[0]}"; w(f"var {v} = {r.choice(['self.c.marks',vars_['marks']])}",d)
                w(f"{v}[k % 3] = ({v}[k % 3] ?? []) + [k]",d); vars_["marks"]=v
            elif k==5 and depth==0:
                t[0]+=1; w(f"let v{t[0]} = ({r.choice(['self.d',vars_['d']])} ?? []).appending(k)",d); vars_["d"]=f".some(v{t[0]})" if 0 else f"dd{t[0]}"; w(f"let dd{t[0]}: [Int]? = .some(v{t[0]})",d)
            elif k==6 and depth<2:
                w(f"if k % {r.randrange(2,4)} == {r.randrange(2)} {{",d)
                for _ in range(r.randrange(1,3)): step(d+1,depth+1)
                if r.random()<.6: ret(d+1)
                w("}",d)
            elif k==7: w(f"seen.add({r.choice(['self.a.count','self.b.count','self.c.names.count',vars_['a']+'.count','self.n'])})",d)
            elif k==8 and names and depth==0:
                n,f=r.choice(names)
                if not f:
                    t[0]+=1; w(f"let o{t[0]} = self.{n}(k + 1, seen)",d); w(f"seen.add(o{t[0]}.a.count + o{t[0]}.b.count)",d)
                    if r.random()<.5: vars_["a"]=f"o{t[0]}.a"
        def ret(d):
            k=r.randrange(5)
            if k==0: e="self"
            elif k==1: e=f"self.copy(a: {vars_['a']}, n: self.n + 1)"
            elif k==2 and names and not r.choice(names)[1]:
                c=[n for n,f in names if not f]; e=f"self.{r.choice(c)}(k, seen)"
            else:
                parts=[]
                if r.random()<.7: parts.append(f"a: {vars_['a']}")
                if r.random()<.6: parts.append(f"b: {vars_['b']}")
                if r.random()<.6: parts.append(f"c: self.c.copy(names: {vars_['names']}, marks: {vars_['marks']})")
                if r.random()<.5: parts.append(f"d: {vars_['d']}")
                parts.append("n: self.n + 1"); e=f"self.copy({', '.join(parts)})"
            if fails and r.random()<.3: w('if k > 4 { return .err("no") }',d)
            w(f"return .ok({e})" if fails else f"return {e}",d)
        for _ in range(r.randrange(2,8)): step(1,0)
        ret(1)
        names.append((f"m{i}",fails))
        out.append(f"    func m{i}(_ k: Int, _ seen: Seen) -> {'Result<Box, String>' if fails else 'Box'} {{\n"+"\n".join(L)+"\n    }")
    for i in range(r.randrange(3,7)): method(i)
    ok=[n for n,f in names if not f] ; bad=[n for n,f in names if f]
    desk="".join(f"    func {n}(_ k: Int, _ seen: Seen) {{ self.box = self.box.{n}(k, seen) }}\n" for n in ok)+"    func read() -> Box { self.box }\n}\n"
    src=HEAD.replace("actor","class Seen { var total: Int = 0\n    let shop: Shop }\nimpl Seen { func add(_ n: Int) { self.total = self.total &* 31 &+ n }\n    func peek() { self.add(self.shop.box.a.count + self.shop.box.b.count) } }\nactor") + desk.replace("seen: Seen","seen: Int").replace("(k, seen) }","(k, Seen(shop: Shop(box: Box()))) }")
    src+="impl Box {\n"+"\n".join(out)+"\n}\nfunc sorted(_ m: [Int: [Int]]) -> [String] { var o: [String] = []\n    for k in 0..<3 { o = o.appending(f\"{(m[k] ?? [])!r}\") }\n    return o }\n"
    if ok:
        of=lambda k: f"self.{ok[k%len(ok)]}({'other.n' if k else '1'}, Seen(shop: Shop(box: {'other' if k else 'Box()'})))"
        src+=f"impl Addable for Box {{ func adding(_ other: Box) -> Box {{ {of(1)} }} }}\nimpl Additive for Box {{ func subtracting(_ other: Box) -> Box {{ {of(2)} }} }}\nimpl Signed for Box {{ func negated() -> Box {{ {of(0)} }} }}\n"
    src+="func show(_ v: Box) -> String { "+show("v")+" }\n"
    body=["let seen = Seen(shop: shop)","var x = Box()","let shop = Shop(box: Box())","var rows = [Box(), Box()]","var map: [Int: Box] = [1: Box()]","let desk = Desk()","var pair = (Box(), 1)","var kept: [Box] = []"]
    places=["x","shop.box","rows[1]"]
    steps=[]
    signs=random.Random(seed) # Operators and `map`, which stand for calls.
    for _ in range(r.randrange(8,16)):
        k=r.randrange(6)
        if ok and k<3 and signs.random()<.7: p=r.choice(places); n=r.choice(ok); steps.append(f"{p} = {p}.{n}({r.choice(['i','i + 1',p+'.a.count % 6'])}, seen)")
        elif ok and k<4 and signs.random()<.3:
            p=signs.choice(places); q=signs.choice([p,p,signs.choice(places)])
            steps.append(signs.choice([f"{p} = {p} + {q}",f"{p} += {q}",f"{p} = -{p}",f"{p} = {p}.copy(d: {p}.d.map {{ d in d.appending(i) }})",f"map[1] = (map[1] ?? Box()) + {q}",f"{p} = {p} + {q}.{signs.choice(ok)}(i, seen)"]))
        elif ok and k==3: n=r.choice(ok); steps.append(f"map[1] = (map[1] ?? Box()).{n}(i, seen)"); steps.append(f"desk.{n}(i, 0)")
        elif bad: p=r.choice(places); n=r.choice(bad); steps.append(r.choice([f"if case let .ok(y) = {p}.{n}(i, seen) {{ {p} = y }}",f"{p} = {p}.{n}(i, seen)?" ]))
        if r.random()<.25: steps.append(f"kept = kept.appending({r.choice(places)})")
        if r.random()<.1: steps.append("x = rows[1]")
    fn="func run(_ shop: Shop, _ kept: Log) -> Result<Int, String> {\n"+"\n".join("    "+b for b in body if "shop =" not in b and "kept" not in b)+"\n    for i in 0..<9 {\n"+"\n".join("        "+(s.replace("kept = kept.appending(","kept.add(")) for s in steps)+"\n        print(show(x))\n        print(show(rows[1]))\n        print(show(map[1] ?? Box()))\n        print(show(desk.read()))\n        print(show(shop.box))\n        print(seen.total)\n    }\n    return .ok(1)\n}\n"
    fn=fn.replace("    var pair = (Box(), 1)\n","")
    src+="class Log { var all: [Box] = [] }\nimpl Log { func add(_ b: Box) { self.all = self.all.appending(b) } }\n"+fn
    src+='func main() {\n    let shop = Shop(box: Box())\n    let kept = Log()\n    print(f"{run(shop, kept)!r}")\n    print(show(shop.box))\n    for b in kept.all { print(show(b)) }\n}\n'
    # A mutex, whose methods take a `Seen` of their own.
    if ok:
        lock="".join(f"        guarded.withLock {{ v in (v.{r.choice(ok)}(i, Seen(shop: Shop(box: Box()))), {r.choice(['()','i','v.a.count'])}) }}\n" for _ in range(2)).replace("        guarded","        _ = guarded")
        src=src.replace("    for i in 0..<9 {\n",f"    let guarded = Mutex(Box())\n    for i in 0..<9 {{\n{lock}        print(show(guarded.read()))\n",1)
    if seed%2:
        src=src.replace("class Item { let n: Int }","let ended = Atomic(0)\nclass Item { let n: Int }\nimpl Drop for Item { func drop() { _ = ended.add(self.n * self.n + 1) } }",1)
        src=src.replace("func main() {","func all() {",1)+"func main() {\n    all()\n    print(ended.read())\n}\n"
    return src
def one(seed):
    d=tempfile.mkdtemp(prefix="uipfuzz"); f=d+"/p.finch"; open(f,"w").write(gen(seed)); res=[]
    for name,root,mode in (("base",B,["--release"]),("new",T,["--release"]),("newdebug",T,[])):
        c=subprocess.run([root+"/finchc","build",f,"-o",d+"/"+name,"--no-cache","--runtime-lib",root+"/libfinch_rt.a"]+mode,capture_output=True,text=True,stdin=subprocess.DEVNULL)
        if c.returncode: return seed,"refused "+name,c.stderr[:400],0
        x=subprocess.run([d+"/"+name],capture_output=True,text=True,stdin=subprocess.DEVNULL,timeout=60); res.append((x.returncode,x.stdout))
    same=res[0]==res[1]==res[2]
    if same: subprocess.run(["rm","-r","--",d])
    return seed,"same" if same else "DIFFERENT",d,res[0][1].count("\n")
tally={}; lines=0; shown=0
with ThreadPoolExecutor(6) as ex:
    for s,k,info,n in ex.map(one,range(first,first+count)):
        tally[k]=tally.get(k,0)+1; lines+=n
        if k!="same" and shown<3: shown+=1; print(s,k,info)
print(tally,"lines",lines)

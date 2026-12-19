// Rebuild small exhibits using only historical files from the project.
// The web page never needs Git, Vim, external fonts or a syntax service.
import {execFileSync} from "node:child_process";
import {mkdtempSync, readFileSync, writeFileSync, rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import assert from "node:assert/strict";
const git=(rev,path)=>execFileSync("git",["show",rev+":"+path],{encoding:"utf8"});
function save(out,body){
  const file=new URL(out,import.meta.url);
  if(process.argv.includes("--check"))assert.equal(readFileSync(file,"utf8"),body);
  else writeFileSync(file,body);
}
for(const [sha,file,output] of [
  ["7b6e055","assets/finch/marketing/finch-banner.svg","banner.svg"],
  ["7b6e055","assets/finch/marketing/finch-designing-finch.svg","designing.svg"],
  ["d5bb6de","editors/jetbrains/plugin/resources/icons/finch.svg","file-light.svg"],
  ["d5bb6de","editors/jetbrains/plugin/resources/icons/finch_dark.svg","file-dark.svg"]
]){
  const art=git(sha,file);
  assert.doesNotMatch(art,/<script|href=|onload|@import|<foreignObject|\/Users\//i);
  save("art/"+output,art);
}
const readme=git("7b6e055","README.md");
const samples=[...readme.matchAll(/^func quote\(for trip: Trip\)[^]*?^}/gm)].map(m=>m[0]);
assert.equal(samples.length,2);
assert.equal(samples[1].replaceAll("par let","let"),samples[0]);
assert.ok(git("b0bb069","examples/travel_quote.finch").includes(samples[1]));
const kind={func:"keyword.declaration.function",quote:"entity.name.function",Result:"support.type.builtin",par:"storage.modifier",return:"keyword.control.flow"};
const tokens=Object.keys(kind);
const data={samples,tokens:[]};
const bundle=JSON.parse(git("53a39ab","editors/jetbrains/finch.tmbundle/Syntaxes/Finch.tmLanguage.json"));
const syntax=git("b0bb069","editors/vim/syntax/finch.vim");
const tmp=mkdtempSync(join(tmpdir(),"finch-syntax-"));
try {
  writeFileSync(join(tmp,"finch.vim"),syntax);
  writeFileSync(join(tmp,"travel_quote.finch"),samples[1]+"\n");
  const commands=["set nomodeline","edit travel_quote.finch","source finch.vim","let groups = []"];
  for(const token of tokens){
    const rows=samples[1].split("\n");
    const i=rows.findIndex(l=>l.includes(token));
    assert.ok(i>=0);
    commands.push(`call add(groups, synIDattr(synID(${i+1}, ${rows[i].indexOf(token)+1}, 1), 'name'))`);
  }
  commands.push("call writefile(groups, 'output')","qa!");
  writeFileSync(join(tmp,"probe.vim"),commands.join("\n")+"\n");
  execFileSync("vim",["-Nu","NONE","-n","-i","NONE","-es","-S","probe.vim"],{cwd:tmp,timeout:10000});
  const names=readFileSync(join(tmp,"output"),"utf8").trimEnd().split("\n");
  for (const [i,token] of tokens.entries()){
    const vim=names[i], textmate=kind[token]+".finch";
    assert.match(vim,/^finch/);
    const group=Object.values(bundle.repository).flatMap(o=>o.patterns??[]).find(o=>
      o.name===textmate||Object.values(o.captures??{}).some(what=>what.name===textmate));
    assert.ok(group&&new RegExp(group.match).test(samples[1]),token);
    data.tokens.push({token,vim,textmate});
  }
} finally {
  rmSync(tmp,{recursive:true,force:true});
}
const ids=git("25d1e97","crates/finch-sema/src/ids.rs");
data.slots=[...ids.matchAll(/pub const STD_([A-Z0-9]+): Self = Self\((\d+)\);/g)]
  .filter(m=>+m[2]>=12).map(m=>m[1].toLowerCase());
assert.equal(data.slots.length,21);
save("records/projects.json",JSON.stringify(data,null,2)+"\n");
console.log("Verified README, cover, editor icons, Vim groups, TextMate rules and 21 reserved standard library modules.");

// Capture the verification report as it stood at each point in the story.
// Store identical Markdown lines only once. No session logs or dates ship.
import assert from "node:assert/strict";
import {execFileSync} from "node:child_process";
import {readFileSync,writeFileSync} from "node:fs";

const path="docs/verification-report.md";
const tip="6f8438b";
const git=(...args)=>execFileSync("git",args,{encoding:"utf8"});
// Anchor the first report to its offset in the project records.
const start=Number(git("show","-s","--format=%ct","c4d2967"))-76151;
const lines=[],ids=new Map();
const revisions=git("log",tip,"--reverse","--format=%ct %h","--",path).trim().split("\n").map(row=>{
  const [stamp,sha]=row.split(" ");
  const text=git("show",sha+":"+path);
  const ledger=text.match(/^\| \*\*Total\*\* \| \*\*(\d+)\*\* \| \*\*(\d+) \/ \2 CBMC PASS/m);
  assert.ok(ledger,sha);
  const body=text.replace(/nightly-\d{4}-\d\d-\d\d/g,"nightly")
    .replace(/file:\/\/\/nonexistent_virtual_file\.finch/g,"file:/…/nonexistent_virtual_file.finch");
  assert.doesNotMatch(body,/\/Users\/|\/home\/|\b20\d\d-\d\d-\d\d/);
  const rows=body.split("\n").map(line=>{
    if(!ids.has(line)){ ids.set(line,lines.length); lines.push(line); }
    return ids.get(line);
  });
  assert.equal(rows.map(i=>lines[i]).join("\n"),body);
  return {sha,at:Number(stamp)-start,harnesses:+ledger[1],checks:+ledger[2],rows};
});
assert.equal(revisions.length,8);
const file=new URL("records/verification.json",import.meta.url);
const expected=JSON.stringify({lines,revisions},null,2)+"\n";
if(process.argv.includes("--check"))assert.equal(readFileSync(file,"utf8"),expected);
else writeFileSync(file,expected);
console.log("Verified eight editions of "+path+" against Git.");

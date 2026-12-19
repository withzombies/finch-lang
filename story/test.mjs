// Run with node --test story/test.mjs. Test the actual portable build.
import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {Script,runInNewContext} from "node:vm";
import {copyPrompt} from "./copy.mjs";
import "./build.mjs";

const read=path=>readFileSync(new URL(path,import.meta.url),"utf8");
const html=read("../target/story/index.html");
const data=html.match(/id="source">([^]*?)<\/script>/)[1];
const script=html.match(/<script>\n([^]*?)<\/script>/)[1];
const {records,story,preamble,options,setups,briefStars,designs,pauses,replay,
  workers,verification,projects,snippets,screenshots}=JSON.parse(data);
const record=id=>records.find(r=>r.id===id);
// Exercise the functions that ship in the HTML without requiring a DOM.
function between(start,end) {
  const from=script.indexOf(start);
  const to=script.indexOf(end,from);
  assert.ok(from>=0 && to>from,start);
  return script.slice(from,to);
}
const route=runInNewContext(between("function routeFor(","function loadPage(")+"routeFor",{story});
const paths=story.map((_,i)=>route(i).slice(1));
const page=key=>story[paths.indexOf(key)];

test("portable player builds with no remote scripts, fonts or images",()=>{
  new Script(script);
  assert.doesNotMatch(html,/<script[^>]+src=|<img[^>]+src="(?!data:)|url\(["']?https?:\/\//i);
  assert.doesNotMatch(data,/\b(?:19|20)\d\d-\d\d-\d\d|\b\d{1,2}:\d\d(?::\d\d)?(?:\s?[ap]m)?\b|\/Users\/|\/home\/|<USER_REQUEST>|share\.gemini\.google/i);
});

test("the public web transcript differs only by the date on its title",()=>{
  const archive=read("../archive/gemini.txt").replace(/^(.*design exploration), [A-Za-z]+ \d{4}(?=\n)/,"$1");
  const download=preamble+records.filter(r=>!r.chapter).map(r=>
    `===== Exchange ${String(r.number).padStart(2,"0")} =====\n\nQuestion\n\n${r.prompt}\n\nGemini\n\n${r.replies[0].text}`).join("");
  assert.ok(download===archive);
  assert.match(page("web-1").prompt,/native code[^]*Swift and Erlang/);
  assert.match(record("web-24").replies[0].text,/par let/);
  assert.equal(records.find(r=>/Bacon.Rajan/i.test(JSON.stringify(r))).id,"web-36");
  assert.doesNotMatch(record("web-36").prompt,/Bacon/i);
});

test("all prompts remain in order, with only checklist nudges carried forward",()=>{
  assert.deepEqual([0,1,2].map(n=>records.filter(r=>r.chapter===n).length),[66,204,70]);
  assert.equal(story.length,312);
  assert.equal(new Set(paths).size,story.length);
  assert.equal(story.filter(s=>s.lead).length,35);
  const main=story.filter(s=>s.prompt);
  const ordered=main.flatMap(s=>[s.lead,s.record].filter(Boolean));
  assert.deepEqual(new Set(ordered),new Set(records.map(r=>r.id)));
  assert.equal(ordered.length,records.length);
  assert.deepEqual(main.map(s=>s.record),records.map(r=>r.id).filter(id=>paths.includes(id)));
  for(const step of main) assert.equal(step.prompt,copyPrompt(record(step.record)),step.record);
  const normalize=s=>s.trim().replace(/\s+/g," ");
  for(const id of ["launch","goal"]) assert.equal(normalize(page(id).prompt),normalize(record(id).prompt));
  assert.match(page("launch").prompt,/^\/swarm /);
  assert.match(page("goal").prompt,/^\/goal /);
  assert.equal(record("goal").replies.length,20);
  assert.equal(record("showcase").replies.length,8);
});

test("the presentation visits real pages, in order, from first question to waking up",()=>{
  const tour=script.match(/const tourStops=\x60([^\x60]+)\x60/)[1].split(/\s+/);
  assert.equal(tour.length,33);
  assert.equal(new Set(tour).size,tour.length);
  assert.deepEqual(tour,paths.filter(id=>tour.includes(id)));
  assert.equal(tour[0],paths[0]);
  assert.ok(page(tour.at(-1)).finale);
  assert.deepEqual(tour.slice(-4),["showcase","audit","sleep-2","morning"]);
  for(const id of ["decisions","result","goal","sleep","verification","dinner"]) assert.ok(tour.includes(id));
});

test("options, examples and later changes are connected to their prompts",()=>{
  assert.equal(Object.values(options).flat().length,85);
  assert.equal(options.result[0].items.length,6);
  assert.equal(setups["review-55"].samples.length,2);
  assert.ok(options["review-55"][0].items.some(i=>i.key==="C"&&i.selected&&i.recommended));
  assert.equal(briefStars.length,16);
  const features=designs.flatMap(group=>group.features);
  assert.equal(features.length,66);
  assert.equal(features.filter(f=>f.revision).length,23);
  for(const [i,s] of story.entries()) for(const change of s.changes??[]) {
    assert.ok(paths.indexOf(change.to)>i,s.record+" → "+change.to);
  }
  assert.equal(story.flatMap(s=>s.changes??[]).length,110);
  assert.equal(Object.keys(snippets).length,59);
  assert.equal(projects.slots.length,21);
  assert.deepEqual(Object.keys(screenshots),["bridge","editor"]);
  const pasted=records.flatMap(r=>[...(r.formatted??"").matchAll(/^\x60{3}finch\n([^]*?)^\x60{3}/gm)]);
  assert.equal(pasted.length,12);
});

test("active time freezes on breaks and advances during background work",()=>{
  const {activeTime,elapsed}=runInNewContext(
    between("function activeTime(","function escapeText(")+"({activeTime,elapsed})",
    {pauses,pad:n=>String(n).padStart(2,"0")});
  assert.equal(elapsed(page("web-1").elapsed),"Prologue");
  assert.equal(elapsed(page("start").elapsed),"0h");
  assert.equal(pauses.length,27);
  for(const [start,end] of pauses){
    assert.equal(activeTime(start),activeTime(end));
    assert.equal(activeTime(start)-activeTime(start-180),180);
    assert.equal(activeTime(end+1)-activeTime(start),1);
  }
  for(const [id,next] of [["sleep","vim"],["dinner","walkthrough"],["sleep-2","morning"]]){
    assert.equal(paths.indexOf(next),paths.indexOf(id)+1);
    assert.equal(activeTime(page(id).elapsed),activeTime(page(next).elapsed));
  }
  const yes=record("yes").replies.at(-1).elapsed,report=record("report").elapsed;
  assert.equal(activeTime(report)-activeTime(yes),5327);
  const rewrite=record("showcase").replies.at(-1).elapsed;
  assert.equal(replay.at(-1).at,rewrite);
  assert.equal(activeTime(rewrite),86704);
  assert.equal(activeTime(record("audit").elapsed)-activeTime(rewrite),180);
  const end=record("audit").replies.at(-1).elapsed;
  assert.equal(activeTime(end),87225);
  assert.equal(elapsed(end),"24h 14m");
});

test("the second sleep adds neither wall time nor an invented answer to Gemini",()=>{
  assert.deepEqual(paths.slice(-3),["audit","sleep-2","morning"]);
  const reply=record("audit").replies.at(-1);
  for(const key of ["sleep-2","morning"]){
    assert.equal(page(key).elapsed,reply.elapsed);
    assert.equal(page(key).prompt,"");
    assert.equal(page(key).record,"audit");
    assert.equal(record(key),undefined);
  }
  const questions=page("morning").morning;
  assert.equal(new Set(questions.map(q=>q.question)).size,4);
  for(const item of questions) assert.ok(reply.text.includes(item.question));
  assert.equal(story.filter(s=>s.finale).length,1);
});

test("every assignment and each report edition survive the replay",()=>{
  assert.equal(workers.length,98);
  assert.equal(replay.reduce((a,c)=>a+c.assigned,0),workers.length);
  const editions=verification.revisions;
  assert.equal(editions.length,8);
  assert.equal(editions.flatMap(e=>e.issues).length,17);
  assert.deepEqual([editions[0],editions.at(-1)].map(r=>[r.harnesses,r.checks]),[[467,73],[499,94]]);
  for(const rev of editions) assert.ok(rev.rows.every(i=>typeof verification.lines[i]==="string"));
});

test("the constellation keeps all 66 stars individually tappable",()=>{
  const layout=runInNewContext(between("const starPoints=","function spaceStars(")+"starLayout");
  for(const width of [218,240,272,288,300,320,360,390,420,480,540,580,600,690,730]) {
    const {points,height,size}=layout(width);
    assert.equal(points.length,66);
    assert.ok(size>=24);
    for(const [i,[x,y]] of points.entries()) {
      assert.ok(x>=size/2 && x<=width-size/2 && y>=size/2 && y<=height-size/2);
      for(const [u,v] of points.slice(0,i)) assert.ok(Math.max(Math.abs(x-u),Math.abs(y-v))>=24);
    }
  }
});

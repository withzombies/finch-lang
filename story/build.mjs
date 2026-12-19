/** Build the live site and the portable presentation from the same sources. */
import { readFileSync, mkdirSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import { chapters, scenes, cues } from "./scenes.mjs";
import { groups as constellations, briefStars } from "./design.mjs";
import { titleFor } from "./route.mjs";
import { examplesByRecord } from "./examples.mjs";
import { readOptions } from "./options.mjs";
import { copyPrompt, formattedCode } from "./copy.mjs";
import { proposals } from "./proposals.mjs";
import { connectChanges } from "./changes.mjs";
import { digest } from "./gemini.mjs";
import { pauses, validateClock } from "./clock.mjs";
import { prepareFindings } from "./findings.mjs";

const read = (name, encoding = "utf8") => readFileSync(new URL(name, import.meta.url), encoding);
// The repository keeps the verbatim export. The public download omits the
// month/year attached to its title, just like the timeline.
const gemini = read("../archive/gemini.txt").replace(/^(.*design exploration), [A-Za-z]+ \d{4}(?=\n)/,"$1");
const [preamble, ...exchanges] = gemini.split(/^===== Exchange /m);
assert.equal(exchanges.length, 66);

const web = exchanges.map((block, i) => {
  const match = block.match(/^(\d+) =====\n\nQuestion\n\n(.+?)\n\nGemini\n\n(.+)$/s);
  assert.ok(match && +match[1] === i + 1, `Malformed Gemini exchange ${i + 1}`);
  return { id: `web-${i + 1}`, prompt: match[2], replies: [{ text: match[3] }] };
});

const groups = [web, ...["astra", "swarm"].map(name => JSON.parse(read(`records/${name}.json`)))];
const review=JSON.parse(read("records/review.json"));
assert.equal(review.length,65);
groups[1].push(...review);
groups[1].sort((a,b)=>a.elapsed-b.elapsed);
const records = groups.flatMap((group, chapter) => group.map((entry, i) => ({
  ...entry, chapter, number: i + 1
})));

const lookup = new Map(records.map(entry => [entry.id, entry]));
for(const entry of records) {
  const formatted=formattedCode(entry.id,entry.prompt);
  if(formatted!==entry.prompt) {
    entry.formatted=formatted;
    const pasted = s=>[...s.matchAll(/^```finch\n([^]*?)^```/gm)].map(m=>m[1]);
    const before=pasted(formatted);
    assert.equal(before.length,entry.id==="walkthrough"?9:1);
    assert.deepEqual(pasted(copyPrompt(entry)),before,entry.id);
  }
}
const options = readOptions(lookup);
for (const entry of groups[1]) {
  const ref = entry.prompt.match(/\b[Oo]ption ([A-Da-d])\b|\b(?:like|pick|definitely|choose) ([A-D])\b/);
  if (ref) assert.ok(options[entry.id]?.some(set=>set.items.some(item=>item.key===(ref[1]||ref[2]).toUpperCase())),entry.id);
}
assert.equal(lookup.size, records.length);
assert.doesNotMatch(JSON.stringify(records), /file:\/\/\/[a-z]|\/Users\/|\/home\/|<USER_REQUEST>|<!-- GOAL_|<user_shell_command>|share\.gemini\.google/i);
// Concurrent Astra conversations overlap. Keep the order of prompts across
// the project, and validate progress and completion inside each thread.
const threadOf=entry=>entry.thread??entry.chapter;
assert.equal(groups[1][0].elapsed,0);
const latest=new Map();
for (const entry of records.filter(r=>r.elapsed!=null)) {
  const thread=threadOf(entry);
  for(const message of [entry,...entry.replies]) {
    assert.ok(Number.isInteger(message.elapsed)&&message.elapsed>=(latest.get(thread)??0),entry.id);
    latest.set(thread,message.elapsed);
  }
}

function excerpt(full, selector) {
  if (selector === undefined) return full.trim();
  if (Array.isArray(selector)) return selector.map(s => excerpt(full, s)).join("\n\n");
  const value = typeof selector === "number" ? full.split("\n\n")[selector] : selector;
  assert.ok(value && full.includes(value), `Missing passage: ${selector}`);
  return value.trim();
}

// A proposal first opens a feature. It lights up on the reply documenting
// the choice. A later revision never changes what the chart showed earlier.
function decision(data) {
  const entry = lookup.get(data.record);
  const before = lookup.get(data.asked);
  assert.equal(entry.chapter,1);
  const prompt = excerpt(entry.prompt,data.prompt);
  const proposal = before?.replies.at(-1);
  const agent = proposal ? excerpt(proposal.text,data.proposal) : null;
  const seeded = data.key && briefStars.flat().includes(data.key);
  const opened = Math.min(before?.chapter===0 ? 0 : proposal?.elapsed ?? entry.elapsed,
    seeded ? lookup.get("decisions").elapsed : Infinity);
  const at = entry.replies.at(-1).elapsed;
  assert.ok(opened <= entry.elapsed && entry.elapsed <= at, data.key);
  return { record:entry.id, asked:before?.id, agent, prompt, rule:data.rule, opened, at };
}
const designs = constellations.map(group => ({
  name:group.name,
  features:group.features.map(f => ({
    key:f.key, name:f.name, ...decision(f),
    revision:f.revision && decision(f.revision)
  }))
}));
const stars = designs.flatMap(g => g.features);
assert.equal(stars.length,new Set(stars.map(s => s.key)).size);
const choices = new Map(stars.map(s => [s.key,s]));
assert.ok(designs.every(g => g.features.length === 11));
assert.ok(briefStars.flat().every(key=>choices.has(key)));
assert.equal(briefStars.length,lookup.get("decisions").prompt.split("\n").slice(2).length);

// Only matched passages from the source messages can appear in speech bubbles.
const landmarks = scenes.map((scene,i) => {
  const feature = choices.get(scene.feature);
  const choice = scene.revised ? feature?.revision : feature;
  const entry = lookup.get(scene.record ?? choice?.record);
  assert.ok(entry, `Unknown record: ${scene.record}`);
  const step = { ...scene, landmark:i+1, record:entry.id, chapter: entry.chapter, elapsed: entry.elapsed };
  if (scene.feature) {
    assert.equal(entry.id,choice.record,scene.feature);
    step.asked = choice.asked;
    step.context = choice.agent;
    step.prompt = choice.prompt;
  } else if (scene.asked) {
    const previous = lookup.get(scene.asked);
    assert.equal(previous.chapter,entry.chapter);
    step.context = excerpt(previous.replies[scene.previous ?? 0].text,scene.context);
  }
  if (entry.chapter === 1) step.chartTime = entry.replies.at(-1).elapsed;
  if (scene.demo) {
    step.elapsed = entry.replies[scene.update].elapsed;
  } else if (scene.timeline) {
    step.elapsed = entry.replies[scene.timeline[0].update].elapsed;
    for (const item of scene.timeline) excerpt(entry.replies[item.update].text, item.quote);
  } else {
    if (scene.finale) step.elapsed = entry.replies[scene.update].elapsed;
    if (scene.landed) assert.ok(scene.landed >= step.elapsed && scene.commit);
    if (!choice) step.prompt = excerpt(entry.prompt,scene.prompt);
    // The presentation always includes the complete prompt. The archive
    // retains the original whitespace and spelling as well.
    step.prompt = copyPrompt(entry);
    assert.equal(typeof step.prompt,"string");
    const preferred = scene.update ?? (entry.chapter===1 ? entry.replies.length-1 : 0);
    const slot = typeof scene.answer==="string" ? entry.replies.findIndex(r=>r.text.includes(scene.answer)) : preferred;
    step.update = entry.replies[preferred].text.includes(scene.answer) || slot<0 ? preferred : slot;
    step.answer = excerpt(entry.replies[step.update].text,scene.answer);
  }
  return step;
});

// A nudge to continue the checklist is a transition, not a whole extra stop.
// Preserve its answer as the proposal at the next decision. Match explicit
// record IDs so a short approval or a change of plan is never dropped.
const transitions = new Set([12,17,24,60,66,71,76,83,89,92,96,98,107,109,
  113,116,118,122,127,130,133,135].map(n=>"a-"+n));
for (const n of [13,18,20,22,25,27,29,32,34,36,38,40,45]) transitions.add("review-"+n);
const reviewIntro={
  "readme-1":"While we worked through the language rules, I asked Astra to explain what we were building to someone opening the repository.",
  "assets-1":"In a second conversation we worked on Finch’s first impression. There was a bird to put on the cover. We still had to decide what to put under it.",
  "review-1":"The book was written. Before handing it to Gemini I asked Astra to read it again, this time looking for things that couldn’t work.",
  "review-4":"The number four was an example in a test. I wanted the default to leave room for hundreds of requests waiting on I/O.",
  "review-7":"Astra had offered a new spelling for passing a socket out of a function. A second question about calling a closure twice arrived before I replied to the first.",
  "review-14":"The same socket could be hiding in two copies of a closure. Was atomic reference counting enough?",
  "review-17":"Astra separated two questions. How often can the closure run? And could a socket support concurrent use in its own right?",
  "review-23":"Astra raised a problem with cycles during a handoff. I remembered discussing it with Gemini. We went back to exchange 38.",
  "review-35":"Astra preferred closing the traversal as soon as the loop ended. I wanted the reference I’d kept to keep working.",
  "review-41":"If I don’t know whether the service created my order, asking it to try again might create two orders.",
  "review-49":"Some of these questions sounded familiar. I asked Astra to check the record before handing me another list.",
  "review-55":"Astra first suggested waiting as soon as a closure was created. Walking through the generated code changed the recommendation.",
  "review-58":"What happens if the runtime can’t start a task? This was the last open question on the list before I went back to Gemini.",
  "audit":"The crawler worked. Before I went to bed, I asked Gemini to look for the things we’d missed."
};
const checkpoints=new Set(["review-1","review-17","review-35","review-49","review-55","review-58"]);
const ordered = records.flatMap((entry,i) => {
  const marked = landmarks.filter(s=>s.record===entry.id);
  const epoch = entry.replies.at(-1)?.elapsed ?? entry.elapsed;
  // An unanswered prompt can be followed immediately by another thought.
  // In that case the most recent answer in this thread is still the context.
  const prior = records.slice(0,i).findLast(p=>threadOf(p)===threadOf(entry)&&p.replies.length);
  const last = prior?.chapter===entry.chapter && prior.replies.length ? prior.id : null;
  if (marked.length) {
    return marked.map(step => ({...step,prior:last,finale:false}));
  }
  const title=titleFor(entry);
  assert.ok(title,entry.id);
  const update=Math.max(0,entry.replies.length-1);
  return [{record:entry.id,chapter:entry.chapter,title,elapsed:entry.elapsed,prior:last,
    intro:reviewIntro[entry.id],checkpoint:checkpoints.has(entry.id)||undefined,
    chartTime:entry.chapter===1?epoch:undefined, prompt:copyPrompt(entry),
    update, answer:entry.replies[update]?.text ?? ""}];
});
const story = ordered.flatMap((step,i)=>{
  if (transitions.has(step.record)) {
    assert.ok(!step.landmark && lookup.get(step.record).replies.length>0,step.record);
    return [];
  }
  if (transitions.has(step.prior)) {
    const previous=ordered.slice(0,i).findLast(s=>s.record===step.prior);
    assert.ok(previous);
    step.lead=step.prior;
    step.leadTitle=previous.title;
  }
  return [step];
});
assert.deepEqual(new Set(story.flatMap(s=>[s.lead,s.record].filter(Boolean))),new Set(records.map(r=>r.id)));
assert.ok(story.every((s,i)=>i===0||s.elapsed==null||s.elapsed>=(story[i-1].elapsed??0)));
assert.equal(story.filter(s=>s.landmark).length,scenes.length);
const setups=proposals(story,lookup,options);
// Keep the interactive figures in sync with the examples being narrated.
for (const [letter,ms] of Object.entries({A:500,B:20,C:80,D:40}))
  assert.ok(lookup.get("a-127").replies.at(-1).text.includes(`| ${letter} | ${ms} ms |`));
assert.match(lookup.get("web-37").replies[0].text,/A\.rc = 2.*B\.rc = 1/);
const summaries=digest(records);
for (const s of story) if (!s.timeline&&!s.demo) s.digest=summaries[s.record];
connectChanges(story,lookup);

// Illustrate each long break where the clock stops. The illustrations do
// not create new transcript entries.
function insertBefore(id,extra) {
  const slot=story.findIndex(step=>step.record===id);
  const prior=story[slot-1];
  assert.ok(prior && prior.elapsed<=extra.elapsed && extra.elapsed<=story[slot].elapsed,id);
  story.splice(slot,0,{record:prior.record,chapter:prior.chapter,prompt:"",...extra});
}
for(const [before,interlude,title,intro] of [
  ["vim","sleep","Time for some sleep","Nine native programs were running. I could close my eyes. Next on my list when I got back? Vim."],
  ["walkthrough","dinner","Dinner break","The crawler had just written 332 files. After dinner I opened the source and started reading it line by line."]
]) {
  const [elapsed]=pauses.find(([,end])=>end===lookup.get(before).elapsed);
  insertBefore(before,{interlude,title,intro,elapsed});
}

// Ryan confirmed a second sleep after the audit. Its four questions are
// taken directly from the reply. The next real prompt hasn't happened yet.
const audit=lookup.get("audit");
const lastAnswer=audit.replies.at(-1);
const questions=[
  ["Which fixes come first?", "Should we land all of Section 1"],
  ["Can a struct mutate itself?", "Loops currently require"],
  ["Do child tasks inherit deadlines?", "Do you prefer **Java"],
  ["Which libraries and tools come next?", "Which of the missing batteries"]
].map(([title,start])=>{
  const line=lastAnswer.text.split("\n").find(l=>l.includes(start));
  assert.ok(line?.trim().endsWith("?"),start);
  return {title,question:line.slice(line.indexOf(start)).trim()};
});
const night={record:audit.id,chapter:audit.chapter,elapsed:lastAnswer.elapsed,prompt:"",checkpoint:true};
const slot=story.findIndex(s=>s.record===audit.id);
assert.ok(slot>=0);
story.splice(slot+1,0,
  {...night,interlude:"sleep-2",title:"A second night’s sleep",
    intro:"Gemini had four questions for me. They could wait until I woke up."},
  {...night,morning:questions,title:"What should Finch do next?",
    intro:"I woke up to four questions."});
story.at(-1).finale=true;
assert.ok(story.every((s,i)=>s.elapsed==null||s.elapsed>=(story[i-1]?.elapsed??0)));
const verification=prepareFindings(JSON.parse(read("records/verification.json")));
insertBefore("editor",{
  verification:true,checkpoint:true,elapsed:verification.revisions[0].at,
  title:"What the tests missed",
  intro:"Kani tried symbolic inputs. Miri followed real executions, checking each memory access. I asked the swarm to write down what it found."
});
const proofLinks={
  "proof-plan":[0,0],proofs:[0,1],assembly:[0,4],findings:[0,2],"proof-log":[0,0],
  bridge:[1,0],editor:[1,0],mocks:[2,0],"proof-update":[2,1],linux:[2,3],
  cores:[3,0],lint:[4,0],throughput:[5,0],memory:[6,0],report:[7,0]
};
for(const [id,[edition,finding]] of Object.entries(proofLinks)) {
  const step=story.find(s=>s.record===id&&!s.interlude);
  assert.ok(step&&verification.revisions[edition].issues[finding]);
  step.proof=[edition,finding];
}
for (const edition of verification.revisions) {
  assert.ok(lookup.has(edition.step));
  assert.ok(!pauses.some(([from,to])=>edition.at>from&&edition.at<to));
}

const workers = JSON.parse(read("records/workers.json"));
assert.equal(workers.length, 98);
assert.equal(new Set(workers.map(w => w.name)).size, workers.length);
workers.forEach((w,i) => {
  assert.match(w.name, /^[a-z0-9-]+$/);
  assert.ok(w.elapsed >= (workers[i-1]?.elapsed ?? 0));
});

let previousTime = 0;
const replay = cues.map(cue => {
  const step = story.find(s => s.record === cue.record);
  const entry = lookup.get(cue.record);
  const at = cue.at ?? step.landed;
  assert.ok(at > previousTime && at >= entry.elapsed, cue.record);
  const from = previousTime;
  previousTime = at;
  const prompt = copyPrompt(entry);
  return {
    record: cue.record, prompt, at, from: entry.elapsed,
    update: Math.max(0,entry.replies.findLastIndex(r => r.elapsed <= at)),
    title: cue.title ?? step.title, artifact: cue.artifact ?? step.artifact,
    outcome: cue.outcome ?? step.outcome, correction: cue.correction,
    assigned: workers.filter(w => w.elapsed > from && w.elapsed <= at).length
  };
});
assert.equal(replay.reduce((n,c) => n + c.assigned, 0), workers.length);
validateClock(records,workers,replay,assert);

const travel = read("../examples/travel_quote.finch");
const hello = read("../examples/hello_42.finch");
const example = {
  hello: hello.slice(hello.indexOf("func add")).trim(),
  quote: travel.match(/^func quote\(.*?^\}/ms)?.[0],
  sequential: travel.match(/^func sequentialQuote\(.*?^\}/ms)?.[0]
};
const snippets = JSON.parse(read("records/snippets.json"));
const projects = JSON.parse(read("records/projects.json"));
assert.equal(projects.slots.length,21);
for(const moduleName of projects.slots) {
  assert.ok(lookup.get("batteries").replies.some(r=>r.text.includes("`"+moduleName+"`")),moduleName);
}
for (const [key,record] of Object.entries(examplesByRecord)) {
  assert.ok(lookup.has(key),key);
  for (const panel of record.panels) assert.ok(snippets[panel.id],panel.id);
}
const screenshots = {
  bridge: {
    file: "main.finch", source: snippets["bridge-view"].code,
    error: "cannot find value `stats` in this scope: not found in scope",
    fix: "The language server now reads the editor’s file URL and finds the Rust binding in finch.toml."
  },
  editor: {
    file: "kv_network_server.finch",
    source: snippets["server-view"].code,
    error: "duplicate declaration of `sortedStrings(_:)` (overloading by type or `where` clause is not allowed): conflicting declaration here",
    fix: "The language server now checks standalone examples separately. Their helper names no longer collide."
  }
};
assert.match(screenshots.bridge.source,/stats\.weightedSum\(10, 4, 8\)/);
assert.match(screenshots.editor.source,/func stringLess[\s\S]+func sortedStrings/);
assert.ok(example.hello.includes("add(19, 23)") && example.quote.includes("par let") && example.sequential);

const mime = { woff2: "font/woff2", svg: "image/svg+xml", webp: "image/webp" };
function inlineAsset(name) {
  const type = mime[name.split(".").pop()];
  assert.ok(type, `Unexpected asset: ${name}`);
  return `data:${type};base64,${read(name, null).toString("base64")}`;
}
const licenses = ["jersey-10", "space-grotesk", "silkscreen"]
  .map(name => read(`fonts/${name}-LICENSE.txt`)).join("\n");
const css = read("style.css").replace(/url\(([\w./-]+)\)/g, (_, name) => `url("${inlineAsset(name)}")`);
const json = JSON.stringify({ chapters, story, records, preamble, example, workers, replay, designs, screenshots, options, briefStars, snippets, examplesByRecord, setups, pauses, verification, projects }).replaceAll("<", "\\u003c");
assert.doesNotMatch(preamble,/\d{4}/);
assert.ok(!/\b(?:19|20)\d\d-\d\d-\d\d|\b\d{1,2}:\d\d(?::\d\d)?(?:\s?[ap]m)?\b|\/Users\/|\/home\//i.test(json),"Private clock or path in public story");

// The delivered file is fully usable from file://, including search and export.
const html = read("template.html")
  .replace(/src="(art\/[\w.-]+)"/g, (_, name) => `src="${inlineAsset(name)}"`)
  .replace("<!-- favicon -->", () => `<link rel="icon" href="${inlineAsset("art/finch.svg")}">`)
  .replace("<!-- styles -->", () => `<style>\n${css}\n</style>`)
  .replace("<!-- symbols -->", () => read("icons.svg"))
  .replace("<!-- data -->", () => `<script type="application/json" id="source">${json}</script>`)
  .replace("<!-- scripts -->", () => `<script>\n${["reader.js","diagnostics.js","thread.js","demonstrations.js","projects.js","verification.js","player.js","sky.js","swarm.js"].map(name=>read(name)).join("\n")}\n</script>`)
  .replace("<!-- font licenses -->", () => `<template id="licenses">${licenses.replaceAll("&", "&amp;").replaceAll("<", "&lt;")}</template>`);

const out = fileURLToPath(new URL("../target/story/", import.meta.url));
mkdirSync(out, { recursive: true });
writeFileSync(out + "index.html", html);
console.log(`Built ${story.length} scenes and ${records.length} exchanges in ${out}index.html`);

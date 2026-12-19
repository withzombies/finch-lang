const cover = byId("cover");
const player = byId("player");
const action = byId("action");
const map = byId("map");
const rail = byId("rail");
const soundtrack = byId("sound");
const motionPref = window.matchMedia("(prefers-reduced-motion: reduce)");
const milestoneIndices = story.flatMap((s,i) => s.milestone ? [i] : []);
// The optional presentation uses exactly the same pages as the chronological
// story. Lead-in proposals, prompts, examples, replies and links all remain.
const tourStops=`web-1 web-25 web-31 web-37 start decisions result a-13 parmap
  review-17 review-55 brief launch goal build-log compiler sleep vim bridge
  verification library batteries linux cores memory yes report dinner walkthrough showcase
  audit sleep-2 morning`
  .split(/\s+/).map(key=>story.findIndex((s,i)=>routeFor(i)==="#"+key));
byId("tour-name").textContent=`Take the ${tourStops.length}-stop tour`;
const allStops=story.map((s,i)=>i);
let stops=allStops;
const touring=()=>stops===tourStops;
const ordinal=()=>stops.indexOf(current);
const adjacent=delta=>stops[ordinal()+delta]??(delta<0?-1:story.length);
let current = -1;
let currentUpdate = 0;
let animated = !motionPref.matches;
let autoplay = false;
let timer;
let audio;

function buttonIcon(button, symbol, label) {
  button.querySelector("use").setAttribute("href", "#i-"+symbol);
  button.setAttribute("aria-label", label);
  button.title = label;
}

function chime(notes = [523,784]) {
  if (!audio || soundtrack.getAttribute("aria-pressed") !== "true") return;
  if (audio.state === "suspended") audio.resume();
  notes.forEach((hz,i) => {
    const tone = audio.createOscillator(), gain = audio.createGain();
    tone.type = "triangle";
    tone.frequency.value = hz;
    const start = audio.currentTime + i*.073;
    gain.gain.setValueAtTime(.001, start);
    gain.gain.linearRampToValueAtTime(.084, start+.012);
    gain.gain.exponentialRampToValueAtTime(.001,start+.21);
    tone.connect(gain).connect(audio.destination);
    tone.start(start); tone.stop(start+.23);
  });
}
soundtrack.hidden = !window.AudioContext;
soundtrack.onclick = () => {
  audio ??= new AudioContext();
  const on = soundtrack.getAttribute("aria-pressed") !== "true";
  soundtrack.setAttribute("aria-pressed",on);
  buttonIcon(soundtrack, on ? "volume" : "mute", on ? "Turn off sound" : "Turn on sound");
  chime([440,659,880]);
};
function setMotion(allow) {
  animated = allow;
  document.body.classList.toggle("still", !allow);
  buttonIcon(byId("motion"), allow ? "pause" : "play",allow ? "Pause animation" : "Resume animation");
}
setMotion(animated);
motionPref.addEventListener("change",e => setMotion(!e.matches));
byId("motion").onclick = () => setMotion(!animated);
const fullscreen = byId("fullscreen");
fullscreen.hidden = !document.fullscreenEnabled;
fullscreen.onclick = async () => {
  try {
    if (document.fullscreenElement) await document.exitFullscreen();
    else await document.documentElement.requestFullscreen();
  } catch { fullscreen.hidden = true; }
};
document.addEventListener("fullscreenchange",() => {
  const inFull = Boolean(document.fullscreenElement);
  buttonIcon(fullscreen,inFull ? "exit" : "full",inFull ? "Exit full screen" : "Enter full screen");
});

// A stable star field avoids a jump on each page change.
let seed = 42;
const random = () => (seed = (1664525*seed+1013904223)>>>0) / 4294967296;
for (let i=0; i<128; i++) {
  const star = document.createElement("b");
  const large = i%12===0;
  const x = random()*100, y = random()*87;
  if (x>28 && x<72 && y>19 && y<69) continue;
  const color = ["#cef9ff","#ffe5a4","#d1b4ff","#feaebe"][i%4];
  const size = large ? 8 + random()*8 : 1 + random()*2;
  star.style.cssText = `left:${x}%;top:${y}%;color:${color};--s:${Math.round(size)}px;--pace:${1+random()*3}s;--delay:${-random()*5}s`;
  if (large) star.className = "big";
  byId("stars").append(star);
}

function character(id, interactive = false) {
  const role = id === "bot" ? "robot" : "Ryan";
  const tag = interactive ? "button" : "span";
  const attrs = interactive ? `aria-label="Say hi to ${role}"` : 'aria-hidden="true"';
  return `<${tag} class="character ${id}" ${attrs}><span class="sprite"></span></${tag}>`;
}
function bee(i, extra = "") {
  return `<span class="bee ${extra}" style="--i:${i}" aria-hidden="true">${icon("bee")}</span>`;
}
for (const actor of cover.querySelectorAll(".actor")) {
  const name = actor.dataset.character;
  actor.innerHTML = character(name,true);
  actor.querySelector("button").onclick = e => {
    chime(name === "bot" ? [659,988,784,1175] : [523,659,784,1047]);
    const root = e.currentTarget;
    root.querySelector(".pop")?.remove();
    root.insertAdjacentHTML("beforeend", icon("heart","pop"));
    const heart = root.querySelector(".pop");
    setTimeout(() => heart.remove(),1100);
  };
  if (name === "bot") actor.insertAdjacentHTML("beforeend",bee(0,"scout")+bee(1,"follower"));
}

byId("milestones").innerHTML = milestoneIndices.map((i,k) => {
  const step = story[i];
  return `<button class="stop" data-step="${i}" title="Jump to ${escapeText(step.title)}">
    <span class="node">${k===0 ? icon("star") : "<i></i>"}</span>
    <strong>${step.milestone}</strong><small>${elapsed(step.elapsed)}</small></button>`;
}).join("");

byId("chapter-list").innerHTML = chapters.map((chapter,n) => {
  const rows = story.map((step,i) => {
    if (step.chapter !== n) return "";
    const big = step.milestone || step.checkpoint;
    return `<button data-step="${i}" class="point ${big ? "key-point" : ""}">
      <span>${step.elapsed == null ? "Q"+pad(entryFor(step).number) : elapsed(step.elapsed)}</span>
      <i></i><strong>${escapeText(step.title)}${step.changes?`<small class="map-change">${step.changes.map(c=>inline(c.note)).join(" ")}</small>`:""}</strong>
      ${big ? icon("star") : ""}
    </button>`;
  }).join("");
  return `<section><h3>${chapter.name} <small>${chapter.setting}</small></h3>${rows}</section>`;
}).join("");

const mapSearch=byId("filter-steps");
const mapText=story.map(s=>{
  if(s.record==="batteries")return [s.title,s.prompt,s.intro,"standard library",...projects.slots,...Object.values(moduleDescriptions).flat()].join(" ").toLowerCase();
  if(s.interlude)return [s.title,s.intro,s.interlude,"break pause",s.interlude==="sleep-2"?"second sleep night wake up":""].join(" ").toLowerCase();
  if(s.morning)return [s.title,s.intro,"morning wake up",...s.morning.flatMap(q=>[q.title,q.question])].join(" ").toLowerCase();
  if(s.verification)return [s.title,s.intro,"verification report ledger",...verification.revisions.flatMap(r=>r.issues.flatMap(b=>[b.tab,b.method,b.title,b.problem,b.fix]))].join(" ").toLowerCase();
  const entry=entryFor(s);
  const stars=designs.flatMap(g=>g.features).filter(f=>f.record===s.record).map(f=>f.name);
  return [s.title,s.leadTitle,s.milestone,s.intro,s.outcome,entry.prompt,...stars,...(s.changes??[]).map(c=>c.note),...(options[s.record]??[]).map(set=>set.title)].join(" ").toLowerCase();
});
const specialSteps=new Set(["decisions","a-13","a-59","a-65","vim","jetbrains","lsp","stdlib","library","bridge","editor","native","sql","whole-site","memory","queue","showcase"]);
const outcomes=document.createElement("section");
outcomes.id="outcome-list";
outcomes.innerHTML="<h3>Swarm outcomes <small>Elapsed at each outcome</small></h3>"+replay.map((cue,i)=>
  `<button class="point key-point" data-outcome="${i}"><span>${elapsed(cue.at)}</span><i></i>
      <strong>${escapeText(cue.title)}</strong>${icon("bee")}</button>`).join("");
byId("chapter-list").append(outcomes);
function filterSteps(mode) {
  const selected=mode??map.querySelector("[data-map][aria-pressed=true]").dataset.map;
  map.dataset.mode=selected;
  const query=mapSearch.value.toLowerCase().trim();
  for(const button of map.querySelectorAll("[data-map]"))button.setAttribute("aria-pressed",button.dataset.map===selected);
  for(const button of map.querySelectorAll("[data-step]")) {
    const index=+button.dataset.step;
    const step=story[index];
    const show=selected==="all" || selected==="tour"&&tourStops.includes(index) || (selected==="highlights" && (step.checkpoint||step.milestone||specialSteps.has(step.record))) ||
      (selected==="changes"&&step.changes) || (selected==="choices"&&options[step.record]) ||
      (selected==="code" && !step.interlude&&!step.morning&&(step.demo||step.screenshot||examplesByRecord[step.record]||["web-25","assets-5","vim","jetbrains"].includes(step.record)||setups[step.record]||step.digest?.includes("```")||step.prompt.includes("```")));
    button.hidden=!(show&&mapText[index].includes(query));
  }
  for(const [i,button] of outcomes.querySelectorAll("[data-outcome]").entries()) {
    const cue=replay[i];
    button.hidden=selected!=="swarm"||![cue.title,cue.prompt,cue.outcome].join(" ").toLowerCase().includes(query);
  }
  for(const area of map.querySelectorAll("#chapter-list section"))area.hidden=!area.querySelector(".point:not([hidden])");
  byId("no-steps").hidden=!!map.querySelector(".point:not([hidden])");
  map.querySelector(".map-scroll").scrollTop=0;
}
mapSearch.oninput=()=>filterSteps();
mapSearch.onkeydown=e=>{
  if(e.key==="Enter"&&!e.isComposing)map.querySelector(".point:not([hidden])")?.click();
};
map.addEventListener("click",event=>{
  const button=event.target.closest("button");
  if(!button)return;
  if(button.dataset.map)filterSteps(button.dataset.map);
  if(button.dataset.outcome!=null){
    map.close();
    openSwarm(+button.dataset.outcome,true);
  }
});
filterSteps("all");

function chooseRoute(short){
  stops=short?tourStops:allStops;
  byId("exit-tour").hidden=!short;
  rail.setAttribute("aria-valuemax",stops.length);
  rail.setAttribute("aria-label",short?"Tour stop":"Story step");
  rail.innerHTML=stops.map(i=>`<span data-step="${i}" class="tick ${story[i].milestone||story[i].checkpoint?"key-tick":""}" aria-hidden="true"><i></i></span>`).join("");
}
chooseRoute(false);
const preview = byId("preview");
let dragging;
function indexAt(clientX) {
  const box = rail.getBoundingClientRect();
  const i = Math.floor(stops.length*(clientX-box.left)/box.width);
  return stops[Math.max(0,Math.min(stops.length-1,i))];
}
function previewStep(index) {
  const tick = rail.children[stops.indexOf(index)];
  rail.querySelector(".highlight")?.classList.remove("highlight");
  tick.classList.add("highlight");
  const step = story[index];
  preview.textContent = `${elapsed(step.elapsed)} · ${step.title}`;
  preview.hidden = false;
  const x = tick.offsetLeft+tick.offsetWidth/2;
  const limit = preview.offsetWidth/2;
  preview.style.left = limit*2 > rail.clientWidth ? "50%" : Math.max(limit,Math.min(rail.clientWidth-limit,x))+"px";
}
function clearPreview() {
  preview.hidden = true;
  rail.querySelector(".highlight")?.classList.remove("highlight");
  dragging = undefined;
}
rail.onpointerdown = e => {
  if (!e.isPrimary || e.button !== 0) return;
  e.preventDefault();
  setAuto(false);
  dragging = e.pointerId;
  rail.setPointerCapture(dragging);
  previewStep(indexAt(e.clientX));
};
rail.onpointermove = e => {
  if (e.isPrimary && (e.pointerType !== "touch" || e.pointerId === dragging)) previewStep(indexAt(e.clientX));
};
rail.onpointerup = e => {
  if (e.pointerId !== dragging) return;
  clearPreview();
  jump(indexAt(e.clientX));
};
rail.onpointercancel = rail.onlostpointercapture = rail.onblur = clearPreview;
rail.onpointerleave = () => { if (dragging == null) clearPreview(); };
rail.onfocus = () => previewStep(current);
rail.onkeydown = e => {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const at=ordinal();
  const index = {ArrowLeft:at-1,ArrowRight:at+1,ArrowDown:at-1,ArrowUp:at+1,
    Home:0,End:stops.length-1,PageUp:at+5,PageDown:at-5}[e.key];
  if (index == null) return;
  e.preventDefault();
  jump(stops[Math.max(0,Math.min(stops.length-1,index))]);
  rail.focus({preventScroll:true});
};

function updatePosition(seconds) {
  byId("clock").innerHTML = icon("clock") + elapsed(seconds);
  byId("clock").title=seconds==null?"The web export has no timestamps":"Active time includes background work and skips long idle gaps. Open timeline.";
  byId("clock").setAttribute("aria-label",elapsed(seconds)+(seconds == null ? ", open timeline" : " active time, open timeline"));
  const at=ordinal()+1;
  byId("position").textContent = `${pad(at)} / ${stops.length}`;
  rail.setAttribute("aria-valuenow",at);
  rail.setAttribute("aria-valuetext",`${at}. ${story[current].title}, ${elapsed(seconds)}`);
  document.querySelectorAll(".point[data-step],.tick").forEach(button => {
    const index = +button.dataset.step;
    button.classList.toggle("done",index < current);
    if (index === current) button.setAttribute("aria-current","step");
    else button.removeAttribute("aria-current");
  });
}

function bubble(person, name, text, note, expansion, rich = false) {
  const id = person === "ryan" ? "left" : "right";
  const tag = note ? `<small>${note}</small>` : "";
  const toggle = expansion ? `<button class="expand" data-speech="${expansion}" aria-expanded="false">Full ${expansion}</button>` : "";
  return `<div class="dialogue ${id}">
    <div class="talker">${character(person)}</div>
    <div class="bubble"><h2>${name}${tag}${toggle}</h2>${rich ?
      `<blockquote class="message verbatim">${markdown(text,person==="ryan")}</blockquote>` :
      `<blockquote>${inline(text).replaceAll("<br><br>",'<span class="paragraph"></span>')}</blockquote>`}</div>
  </div>`;
}

// Full prompts and source answers stay inside the scene. No trip to the
// separate transcripts reader is needed to follow a technical digression.
action.addEventListener("click",event => {
  const button = event.target.closest("[data-speech]");
  if (!button) return;
  setAuto(false);
  const step = story[current];
  const entry = entryFor(step);
  const type = button.dataset.speech;
  const box = button.closest(".bubble");
  const open = button.getAttribute("aria-expanded") !== "true";
  if (!box.querySelector(".extended")) {
    const text = type === "prompt" ? entry.prompt : type === "proposal"
      ? records.find(r => r.id === step.asked).replies[step.previous ?? 0].text
      : entry.replies[step.update ?? 0].text;
    box.insertAdjacentHTML("beforeend",`<div class="extended message">${markdown(text)}</div>`);
  }
  box.querySelector("blockquote").hidden = open;
  box.querySelector(".extended").hidden = !open;
  button.setAttribute("aria-expanded",open);
  button.textContent = open ? "Collapse" : "Full "+type;
  button.closest(".dialogue").classList.toggle("unfolded",open);
  if (open) box.scrollIntoView({block:"start",behavior:animated?"smooth":"instant"});
});

function outcome(step) {
  const label = step.landed != null ? `<small title="Commit at ${elapsed(step.landed)} elapsed">${elapsed(step.landed)} · ${step.commit}</small>` : "";
  return `<div class="result">
    <div class="cargo">${icon(step.artifact)}${bee(0)}${bee(1)}${bee(2)}</div>
    <div><h3>${step.result}${label}</h3><p>${inline(step.outcome)}</p></div>
  </div>`;
}

function showSketch(step) {
  const prior = {record:"web-24"};
  const full = entryFor(prior).replies[0].text;
  const code = full.match(/func loadDashboard\([^]*?\n\}/)[0];
  const highlighted = highlightCode(code).replaceAll('class="tok-kw">par<','class="tok-kw emphasis">par<');
  action.innerHTML = `<div class="dialogue right proposal">
    <div class="talker">${character("bot")}</div>
    <div class="bubble">
      <h2>Gemini<small>Original sketch</small></h2>
      <pre tabindex="0"><code>${highlighted}</code></pre>
    </div>
  </div>` + bubble("ryan","Ryan",step.prompt,"6 words") +
    bubble("bot","Gemini",step.answer,"","reply");
  const original = document.createElement("button");
  original.className = "quiet";
  original.id = "sketch-source";
  original.innerHTML = icon("file")+"Read the sketch";
  original.onclick = () => { setAuto(false); openReader(prior); };
  byId("exchange").before(original);
}

// These reports follow a single /goal. Changing the selected milestone
// updates the message, elapsed time and the jump into the original thread.
function renderReports(step, index) {
  currentUpdate = index;
  const update = step.timeline[index];
  const reports = entryFor(step).replies;
  const item = reports[update.update];
  const buttons = step.timeline.map((m,i) =>
    `<button data-report="${i}" aria-pressed="${index === i}">
      <b>${elapsed(reports[m.update].elapsed)}</b><span>${m.label}</span></button>`).join("");
  action.innerHTML = `<div class="reports">
    <div class="log-steps" role="group" aria-label="Build reports">${buttons}</div>
    <div class="log-quote">
      <div class="dispatcher">${character("bot")}${bee(0)}${bee(1)}</div>
      <div><h2>Gemini <small>${elapsed(item.elapsed)} elapsed</small></h2>
        <blockquote>${inline(update.quote)}…</blockquote>
        <p>${["251 tests passed","353 tests passed","Native programs running","Compiler and runtime fixes merged","531 tests passed"][index]}</p>
      </div>
    </div></div>`;
  updatePosition(item.elapsed);
}

// The source snippets are pulled from the actual example programs during build.
// Output is recorded. There is no simulated compiler or network call.
const samples = [
  ["hello","First binary","hello_42.finch","42"],
  ["sequential","Sequential","travel_quote.finch","sequential Rome: 500"],
  ["quote","Parallel","travel_quote.finch","parallel Rome: 500\nparallel Paris: 660"]
];
function renderDemo(idx) {
  currentUpdate=idx;
  const [key,,file,output] = samples[idx];
  const code = highlightCode(example[key]).replaceAll('class="tok-kw">par<','class="tok-kw emphasis">par<');
  action.innerHTML = `<div class="demo">
    <div class="samples" role="group" aria-label="Choose a native example">
      ${samples.map((s,i)=>`<button data-sample="${i}" aria-pressed="${idx === i}">${s[1]}</button>`).join("")}
    </div>
    <div class="terminal">
      <div class="terminal-head">${icon("terminal")}${file}<span>macOS arm64</span></div>
      <pre tabindex="0"><code>${code}</code></pre>
      <div class="output"><small>Recorded output</small><pre>${escapeText(output)}</pre></div>
      ${bee(0)}${bee(1)}
    </div></div>`;
}

function secondSleep() {
  // The two scenes meet on one tick of the active clock. The four little
  // stars follow the four questions into the next page.
  action.innerHTML=`<figure class="break-scene sleep second-night">
    <div class="orbit" aria-hidden="true"><i></i><i></i></div>
    <button class="drifter" data-step="${adjacent(1)}" aria-label="Wake up Ryan and read Gemini’s four questions">
      <span class="resting"></span>
      <span class="bubbles" aria-hidden="true">${[0,1,2].map(i=>`<b style="--i:${i}"></b>`).join("")}</span>
    </button>
    <div class="sleep-stars" aria-hidden="true">${[1,2,3,4].map(i=>`<span style="--i:${i}">${icon("star")}<b>?</b></span>`).join("")}</div>
    ${bee(0,"dream-bee")}
    <figcaption>${icon("pause")} Clock paused</figcaption>
  </figure>`;
}

function morning(step) {
  const list=step.morning.map(({title,question},i)=>`
    <details class="wake-question" style="--i:${i+1}">
      <summary><span>${icon("star")}${pad(i+1)}</span>${escapeText(title)}</summary>
      <div class="message">${i===0?"<p>Gemini’s first section covered how locks, database connections and Rust handles pass between tasks.</p>":""}
        <blockquote>${markdown(question)}</blockquote>
      </div>
    </details>`).join("");
  action.innerHTML=`<div class="wake-scene">
    <div class="sunrise" role="img" aria-label="Ryan wakes up and stretches as the sun rises">
      <span class="sun"></span><span class="stretch"></span>${bee(0,"early-bee")}
    </div>
    <section class="wake-questions" aria-label="Open questions from Gemini">${list}</section>
  </div>${step.finale?closing(step.elapsed):""}`;
  for(const item of action.querySelectorAll(".wake-question")) {
    item.addEventListener("toggle",()=>{
      if(!item.open||!item.isConnected)return;
      setAuto(false);
      chime([659,880]);
      if(item.getBoundingClientRect().bottom>readingArea())
        item.scrollIntoView({block:"nearest",behavior:animated?"smooth":"instant"});
    });
  }
}

function intermission(kind) {
  const nap=kind==="sleep";
  const text=nap?"Ryan asleep under a starry blanket":"Ryan with a slice of pizza in zero gravity";
  action.innerHTML=`<figure class="break-scene ${kind}">
    <div class="orbit" aria-hidden="true"><i></i><i></i>${icon("star")}${icon("star")}</div>
    <button class="drifter" title="${nap?"What's he dreaming about?":"Save a slice for the bees"}" aria-label="${text}. ${nap?"Show his dream":"Share the pizza"}" aria-pressed="false">
      <span class="resting"></span>
      <span class="bubbles" aria-hidden="true">${[0,1,2].map(i=>`<b style="--i:${i}">${nap?"":icon("heart")}</b>`).join("")}</span>
      <span class="daydream" aria-hidden="true">${nap?"":icon("heart")}</span>
    </button>
    ${nap ? `<span class="rest-moon" aria-hidden="true"><svg viewBox="0 0 15 15" fill="currentColor"><path d="M5 0h3v1H6v2H5v5h1v1h1v1h2v1h4v-1h2v1h-1v1h-1v1h-2v1H5v-1H3v-1H2v-1H1V9H0V5h1V3h1V2h1V1h2Z"/></svg>${icon("star")}</span>`:bee(1,"hungry")+bee(2,"hungry")}
    <figcaption>${icon("pause")} Clock paused</figcaption>
  </figure>`;
  action.querySelector("button").onclick=event=>{
    setAuto(false);
    const btn=event.currentTarget;
    const pressed=btn.getAttribute("aria-pressed")!=="true";
    btn.setAttribute("aria-pressed",pressed);
    btn.setAttribute("aria-label",text+". "+(pressed?(nap?"Dreaming of 42":"Pizza shared"):(nap?"Show his dream":"Share the pizza")));
    chime(nap?[523,392,330]:[659,784,1047]);
  };
}

// A change is a side trip. Keep chronological Back / Next, and supply a
// separate return link even when the reader follows several changes in a row.
const detours=[];
const changesPanel=byId("changes");
changesPanel.addEventListener("click",event=>{
  const link=event.target.closest("a");
  if(!link||event.altKey||event.metaKey||event.ctrlKey||event.shiftKey)return;
  setAuto(false);
  if(link.dataset.revision)detours.push({from:current,to:+link.dataset.revision,short:touring()});
  event.preventDefault();
  try {
    history.pushState(null,"",link.hash);
    loadPage();
  } catch {
    location.hash=link.hash;
  }
});
function renderChanges(step,index) {
  if(detours.at(-1)?.from===index) detours.pop();
  const back=detours.at(-1);
  if(back?.to!==index)detours.length=0;
  const previous=detours.at(-1)?.from;
  const backLink=previous==null?"":`<a class="go-back" href="${address(previous,detours.at(-1).short)}">${icon("replay")} Return to “${escapeText(story[previous].title)}”</a>`;
  const notes=(step?.changes??[]).map(({label,note,to})=>{
    const dest=stepFor(to);
    const other=story[dest];
    const tag=other.elapsed==null?"Q"+pad(entryFor(other).number):elapsed(other.elapsed);
    return `<a href="${routeFor(dest)}" data-revision="${dest}" title="${escapeText(other.title)}">
      <b>${icon("revision")}${label}</b><span>${inline(note)}</span>
      <small>${tag} ${icon("play")}</small></a>`;
  });
  const rest=notes.length>1?`<details><summary>${notes.length-1} more ${notes.length===2?"change":"changes"}</summary>${notes.slice(1).join("")}</details>`:"";
  changesPanel.innerHTML=backLink+(notes[0]??"")+rest;
  changesPanel.hidden=!changesPanel.firstChild;
}
function render(index) {
  byId("sketch-source")?.remove();
  current = index;
  currentUpdate = 0;
  const step = story[index];
  renderChanges(step,index);
  document.body.classList.toggle("playing",!!step);
  cover.hidden = !!step;
  player.hidden = !step;
  clearPreview();
  document.title = step ? step.title+" · The Making of Finch" : "The Making of Finch";
  if (step) {
    const chapter = chapters[step.chapter];
    player.className = [chapter.id,step.outcome?"delivery":"",step.workers?"fanout":"",step.finale?"final":""].join(" ");
    player.classList.toggle("sketch",step.record === "web-25");
    player.classList.toggle("threaded",Boolean(step.context));
    player.classList.toggle("long-prompt",step.prompt?.length>220);
    player.classList.toggle("in-depth",!step.timeline && !step.demo && !step.interlude&&!step.verification&&!step.morning);
    player.classList.toggle("on-break",!!step.interlude);
    player.classList.toggle("morning",!!step.morning);
    player.classList.toggle("proof-steps",!!step.verification);
    player.classList.toggle("editor-step",["vim","jetbrains","icons"].includes(step.record));
    const sideThread={review:"Astra · review",readme:"Astra · README",assets:"Astra · README"}[entryFor(step).thread];
    byId("setting").textContent = step.interlude?"Intermission":step.morning?"Next morning":step.verification?"Verification report":sideThread??chapter.setting;
    updateSky(step);
    byId("scene-title").textContent = step.title;
    byId("intro").hidden = !step.intro;
    byId("intro").innerHTML = inline(step.intro ?? "");
    byId("next").querySelector("span").textContent = step.finale ? "Replay" : step.interlude==="sleep-2"?"Wake up":"Next";
    byId("next").querySelector("use").setAttribute("href",step.finale ? "#i-replay" : "#i-play");
    byId("exchange").querySelector("span").textContent = step.timeline || step.demo ? "Read build log" : step.morning?"Read the audit exchange":"Read full exchange";
    const watch = byId("watch");
    const cue = step.demo || step.timeline ? 2 : replay.findIndex(c => c.record === step.record);
    watch.hidden = cue < 0 || !!step.interlude || !!step.verification;
    byId("exchange").hidden=!!step.interlude || !!step.verification;
    watch.dataset.cue = cue;
    watch.lastChild.nodeValue = cue <= 0 ? "Watch swarm" : "Replay outcome";
    if(!step.timeline)updatePosition(step.elapsed);
    if (step.timeline) renderReports(step,0);
    else if (step.demo) renderDemo(0);
    else if (step.interlude==="sleep-2") secondSleep();
    else if (step.interlude) intermission(step.interlude);
    else if (step.morning) morning(step);
    else if (step.verification) renderFindings(...proofCoordinates());
    else {
      completeThread(step);
      examplesInMotion(step);
      if(step.proof)addProofLink(step.proof);
      threadAnchors();
    }
    if (animated) {
      const page = byId("page");
      page.getAnimations().forEach(a => a.cancel());
      page.animate([{opacity:.08,transform:"translateY(8px)"},{opacity:1,transform:"translateY(0)"}],{duration:260,easing:"ease-out"});
    }
  } else {
    setAuto(false);
    map.querySelector("[aria-current]")?.removeAttribute("aria-current");
  }
  window.scrollTo(0,0);
  if (!autoplay) (step ? byId("scene-title") : byId("main-title")).focus({preventScroll:true});
  schedule();
}

function address(index,short=touring()){
  return short&&tourStops.includes(index)?"#tour/"+routeFor(index).slice(1):routeFor(index);
}
function jump(index, automatic=false,short=touring()) {
  if (!Number.isInteger(index) || index < -1 || index >= story.length) return;
  if (!automatic && autoplay) setAuto(false);
  for (const modal of [diagnostic,archive,swarm,map,design,ledger]) if (modal.open) modal.close();
  const changed=touring()!==(short&&tourStops.includes(index));
  if(changed)chooseRoute(!touring());
  if (index === current&&!changed) return;
  if (index === -1) chime([440,330]);
  else if (story[index].morning) chime([440,554,659,880]);
  else if (story[index].milestone) chime([523,659,784,1047]);
  else chime(index < current ? [554,440] : [659,831]);
  const hash = address(index);
  try { history.replaceState(null,"",hash); } catch { location.hash = hash; }
  render(index);
}
function routeFor(index) {
  if(index<0)return "#home";
  const step=story[index];
  if (step.timeline) return "#build-log";
  if (step.demo) return "#compiler";
  if (step.verification) return "#verification";
  if (step.morning) return "#morning";
  if (step.interlude) return "#"+step.interlude;
  return "#"+step.record;
}
function loadPage() {
  if (loadSkyLink() || loadSwarmLink()) return;
  const tour=location.hash.match(/^#tour(?:\/([a-z0-9-]+))?$/);
  const hash=tour?"#"+(tour[1]??"web-1"):location.hash;
  if (hash.match(/^#verification(?:-\d+-\d+)?$/)) {
    chooseRoute(!!tour);
    render(proofIndex);
    return;
  }
  const anchor = hash.match(/^#step-(\d+)$/)?.[1];
  const index = anchor ? story.findIndex(s=>s.landmark===+anchor) : story.findIndex((s,i)=>routeFor(i)===hash||s.lead&&"#"+s.lead===hash);
  chooseRoute(!!tour&&tourStops.includes(index));
  render(index);
}

const autoButton = byId("auto");
function setAuto(on) {
  if(!on&&autoplay)window.scrollTo({top:scrollY,behavior:"instant"});
  autoplay = on;
  autoButton.setAttribute("aria-pressed",on);
  autoButton.title = on ? "Pause automatic reading" : "Read through the story automatically";
  autoButton.querySelector("span").textContent = on ? "Pause" : "Autoplay";
  autoButton.querySelector("use").setAttribute("href",on ? "#i-pause" : "#i-play");
  schedule();
}
// A long answer can occupy several screens. Estimate dwell time from the text
// actually visible above the sticky controls, leaving folded material closed.
function readingArea() {
  return Math.max(120,Math.min(innerHeight,player.querySelector(".transport").getBoundingClientRect().top)-14);
}
function visibleWords(bottom) {
  const walker=document.createTreeWalker(byId("page"),NodeFilter.SHOW_TEXT);
  const range=document.createRange();
  let words=0;
  while(walker.nextNode()){
    const node=walker.currentNode, text=node.data.trim();
    if(!text||node.parentElement.closest("button,summary,[hidden],details:not([open]),.references"))continue;
    range.selectNodeContents(node);
    const box=range.getBoundingClientRect();
    if(!box.height||box.bottom<=0||box.top>=bottom)continue;
    const portion=(Math.min(box.bottom,bottom)-Math.max(box.top,0))/box.height;
    words+=text.split(/\s+/).length*portion;
  }
  return words;
}
function readFurther(){
  const height=readingArea(), remaining=action.getBoundingClientRect().bottom-height;
  if(remaining<=6)return false;
  // Clear the control strip and leave a few lines of overlap. If a whole
  // paragraph or listing can fit on the next screen, keep its start visible.
  const overlap=Math.min(78,height*.15);
  let distance=height-overlap;
  for(const block of action.querySelectorAll(".dialogue,.experiment,.exhibit,.result,.prior-agent,.reminder,h3,h4,li,pre,p,figure,.option-board,.finding")){
    const box=block.getBoundingClientRect();
    if(box.top>height*.55 && box.top<distance && box.bottom>=height-10)distance=box.top-14;
  }
  // A few px below the fold shouldn't create an extra screen full of air.
  if(remaining<.42*height)distance=Math.min(distance,remaining+80);
  const top=Math.min(document.documentElement.scrollHeight-innerHeight,scrollY+distance);
  if(top-scrollY<4)return false;
  window.scrollTo({top,behavior:animated?"smooth":"instant"});
  return true;
}
function schedule() {
  clearTimeout(timer);
  delete autoButton.dataset.reading;
  const step = story[current];
  if (!autoplay || !step || document.hidden || document.querySelector("dialog[open]")) return;
  const delay=step.interlude?4600:step.timeline?4700:step.demo?8800:
    Math.min(65000,Math.max(5400,Math.round(visibleWords(readingArea())*222)));
  autoButton.style.setProperty("--dwell",delay+"ms");
  void autoButton.offsetWidth;
  autoButton.dataset.reading="";
  timer = setTimeout(() => {
    if (!autoplay||step!==story[current]||document.hidden||document.querySelector("dialog[open]"))return;
    if(readFurther()){
      timer=setTimeout(schedule,animated?650:80);
    } else if (step.finale) {
      setAuto(false);
      chime([523,659,784,1047]);
    } else if (step.timeline && currentUpdate < step.timeline.length-1) {
      renderReports(step,currentUpdate+1);
      window.scrollTo(0,0);
      chime(); schedule();
    } else if(step.demo && currentUpdate<samples.length-1){
      renderDemo(currentUpdate+1);
      window.scrollTo(0,0);
      chime(); schedule();
    } else jump(adjacent(1),true);
  },delay);
}
function manualReading() {
  if(autoplay)setAuto(false);
}
window.addEventListener("wheel",manualReading,{passive:true});
window.addEventListener("touchmove",manualReading,{passive:true});
byId("page").addEventListener("pointerdown",manualReading,{passive:true});
byId("page").addEventListener("click",manualReading,true);
window.addEventListener("resize",()=>{if(autoplay)schedule()});
document.addEventListener("keydown",event=>{
  if(["PageDown","PageUp","Tab","ArrowDown","ArrowUp"].includes(event.key))manualReading();
});

function dialog(name) {
  setAuto(false);
  if (name === "swarm") { openSwarm(); return; }
  if (name === "design") { openDesign(); return; }
  if (name === "archive") { openReader(); return; }
  if (name === "map") {
    mapSearch.value="";
    filterSteps(touring()?"tour":"all");
    map.showModal();
    const active = map.querySelector('[aria-current]');
    if (cover.hidden && active) active.scrollIntoView({block:"center"});
    else map.querySelector(".map-scroll").scrollTop = 0;
  }
}

document.addEventListener("click", e => {
  const button = e.target.closest("button");
  if (!button) return;
  const {step,dialog:name,sample,report} = button.dataset;
  if (button.id === "watch") openSwarm(+button.dataset.cue);
  else if (step != null) jump(+step,false,button.closest("#map")?map.dataset.mode==="tour":touring());
  else if (name) dialog(name);
  else if (button.classList.contains("close")) button.closest("dialog").close();
  else if (sample != null || report != null) {
    setAuto(false);
    chime();
    if (sample != null) renderDemo(+sample);
    else renderReports(story[current],+report);
    if (button.matches(":focus-visible")) action.querySelector('[aria-pressed="true"]').focus();
  }
});
for (const modal of document.querySelectorAll("dialog")) {
  modal.addEventListener("click",e=>{
    if (e.target !== modal) return;
    const b = modal.getBoundingClientRect();
    if (e.clientX<b.left || e.clientX>b.right || e.clientY<b.top || e.clientY>b.bottom) modal.close();
  });
}
byId("home").onclick = () => jump(-1);
byId("start").onclick = () => jump(0,false,false);
byId("exit-tour").onclick=()=>jump(current,false,false);
byId("next").onclick = () => jump(current === story.length-1 ? 0 : adjacent(1));
byId("back").onclick = () => jump(adjacent(-1));
byId("exchange").onclick = () => {
  setAuto(false);
  const step = story[current];
  openReader(step.timeline ? {...step,update:step.timeline[currentUpdate].update} : step.demo ? step : {record:step.record});
};
autoButton.onclick = () => {
  if (!autoplay && story[current]?.finale && action.getBoundingClientRect().bottom<=readingArea()+6) jump(0);
  setAuto(!autoplay);
};

document.addEventListener("visibilitychange",schedule);
window.addEventListener("hashchange",loadPage);
document.addEventListener("keydown",e => {
  if (e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented || e.isComposing) return;
  const key = e.key;
  if (diagnostic.open||ledger.open) return;
  if (archive.open) {
    if (e.target !== query && (key === "ArrowRight" || key === "ArrowLeft") &&
        (archive.dataset.view === "page" || !window.matchMedia("(max-width:760px)").matches)) {
      e.preventDefault(); turnPage(key === "ArrowLeft" ? -1 : 1);
    }
    return;
  }
  if (map.open || byId("swarm").open || design.open) return;
  if ([" ","Enter"].includes(key) && e.target.closest("a,button,input,select,summary,pre")) return;
  if (e.repeat && [" ","Enter"].includes(key)) return;
  if (key === "ArrowRight" || key === "Enter" || key === " ") {
    e.preventDefault();
    if (key === " " && autoplay) setAuto(false);
    else if (current === story.length-1 && key !== "ArrowRight") jump(0);
    else jump(adjacent(1));
  } else if (key === "ArrowLeft") {
    e.preventDefault(); jump(adjacent(-1));
  } else if (key === "Home" || key === "Escape") jump(-1);
  else if (key === "End") jump(story.length-1);
  else if (key === "t") dialog("map");
  else if (key === "c") dialog("design");
  else if (key === "s") dialog("swarm");
});

let swipe;
player.addEventListener("touchstart",e => {
  swipe = e.touches.length === 1 && !e.target.closest("button,pre,a,summary,.table,#rail") ? e.touches[0] : null;
},{passive:true});
player.addEventListener("touchend",e => {
  if (!swipe) return;
  const dx=e.changedTouches[0].clientX-swipe.clientX;
  const dy=e.changedTouches[0].clientY-swipe.clientY;
  swipe=null;
  if (Math.abs(dx)>64 && Math.abs(dy)<Math.abs(dx)*.5) jump(adjacent(dx<0 ? 1 : -1));
},{passive:true});

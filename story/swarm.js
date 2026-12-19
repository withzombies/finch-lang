// A cue is one outcome. The original prompts can overlap, so the honeycomb
// fills in the order of recorded assignments, up to each outcome's time.
const swarm = byId("swarm");
const comb = byId("comb");
const cueRange = byId("cue");
const playCue = byId("play-cue");
const delivered = byId("delivered");
const flights = byId("bees");
const cueTotals = replay.map(c => workers.filter(w => w.elapsed <= c.at).length);
const workerCues = workers.map((w,i) => cueTotals.findIndex(n => n > i));
const workerLabel = i => `${workers[i].name} · ${elapsed(workers[i].elapsed).replace(" ","\u00a0")}`;
const speeds = [1,1.5,2,.75];
let speedIndex = 0, cueIndex = 0, timeIntoCue = 0, lastFrame = 0;
let swarmReturn;
let frame, running = false, finished = false, visibleCount = -1;

byId("coordinator").innerHTML = character("bot");
cueRange.max = replay.length;
comb.innerHTML = workers.map((_,i) =>
  `<button tabindex="${i===0?0:-1}" data-worker="${i}" ${i%30 >= 15 ? "data-offset" : ""}
    aria-label="${workerLabel(i)}, go to ${escapeText(replay[workerCues[i]].title)}"><i></i></button>`
).join("");

function labelWorker() {
  const hovered = comb.querySelector("button:hover,button:focus-visible");
  const i = hovered ? +hovered.dataset.worker : visibleCount-1;
  byId("bee-label").textContent = i >= 0 ? workerLabel(i) : "Gemini coordinating";
}
function setWorker(index) {
  const next = comb.children[index];
  if (!next) return;
  comb.querySelector('[tabindex="0"]').tabIndex = -1;
  next.tabIndex = 0;
}
comb.onfocusin = comb.onfocusout = comb.onpointerover = comb.onpointerleave = labelWorker;
comb.onclick = e => {
  const index = e.target.closest("button")?.dataset.worker;
  if (index == null) return;
  seekCue(workerCues[+index]);
  setWorker(+index);
  byId("bee-label").textContent = workerLabel(+index);
};
comb.onkeydown = e => {
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const offset = {ArrowLeft:-1,ArrowRight:1,ArrowUp:-15,ArrowDown:15}[e.key];
  if (!offset) return;
  e.preventDefault();
  const index = +e.target.dataset.worker + offset;
  if (!comb.children[index]) return;
  setWorker(index);
  comb.children[index].focus();
};
function fillComb(count) {
  if (visibleCount === count) return;
  const previous = cueTotals[cueIndex-1] ?? 0;
  Array.from(comb.children).forEach((cell,i) => {
    cell.className = i >= count ? "" : i < previous ? "filled" : "filled fresh";
  });
  visibleCount = count;
  byId("total").textContent = `${count} / ${workers.length}`;
  labelWorker();
}

function showCue(index, play) {
  cueIndex = index;
  const cue = replay[index];
  finished = false;
  timeIntoCue = 0;
  visibleCount = -1;
  lastFrame = 0;
  const continued = replay[index-1]?.record === cue.record;
  const kind = continued ? "Same prompt" : cue.correction ? "Correction" : "Prompt";
  const long=cue.prompt.length>345;
  const earlier=cue.record==="yes" ? `<div class="replay-prior">Gemini asked to launch the fixes, shared task pool and crawler rewrite.</div>` : "";
  byId("dispatch").classList.toggle("correction",!!cue.correction);
  byId("dispatch").innerHTML = `${character("ryan")}
    <div><h3>Ryan <small>${kind} · ${elapsed(cue.from)}</small>
      <button class="source-link" data-step="${stepFor(cue.record)}">Open step</button></h3>
    ${earlier}<blockquote class="message ${long?"long-dispatch":""}" ${long?'tabindex="0"':""}>${markdown(cue.prompt,true)}</blockquote></div>`;
  delivered.innerHTML = `<div class="prize">${icon(cue.artifact)}</div>
    <div><h3>${escapeText(cue.title)}<small>${elapsed(cue.at)} elapsed</small></h3>
    <p>${inline(cue.outcome)}</p></div>`;
  // The individual cells are assignments. The flying bees illustrate activity,
  // including work from previous waves that continues between new assignments.
  const size = Math.min(8,Math.max(3,cue.assigned));
  flights.innerHTML = Array.from({length:size},(_,i) => bee(i)).join("");
  setWorker(Math.max(cueTotals[index]-1,0));
  cueRange.value = index+1;
  cueRange.setAttribute("aria-valuetext",`${index+1} of ${replay.length}. ${cue.title}, ${elapsed(cue.at)}`);
  cueRange.style.setProperty("--progress",100*index/(replay.length-1)+"%");
  byId("cue-index").textContent = `${pad(index+1)} / ${replay.length}`;
  byId("previous-cue").disabled = !index;
  byId("next-cue").disabled = index === replay.length-1;
  byId("swarm-source").title = "Read the original prompt and Gemini’s response";
  if(swarm.open) {
    try {history.replaceState(null,"","#swarm-"+(index+1))}catch{}
  }
  swarm.querySelector(".theater").scrollTop = 0;
  drawCue(play && animated);
}

function drawCue(inMotion) {
  const cue = replay[cueIndex];
  const progress = inMotion ? Math.min(1, timeIntoCue/2300) : 1;
  const count = cueTotals[cueIndex] - Math.ceil(cue.assigned * (1-progress));
  fillComb(count);
  const waiting = progress < 1;
  if (!waiting && delivered.classList.contains("waiting") && inMotion) chime([659,988]);
  delivered.classList.toggle("waiting", waiting);
  // Three staggered curved routes across the screen. The worker sprites fly
  // back to the coordinator as soon as they deliver their packages.
  const sprites = Array.from(flights.children);
  sprites.forEach((sprite,i) => {
    const lane = i%3;
    const slots = Math.ceil((sprites.length-lane)/3);
    const period = 3300 + lane*510;
    const shift = slots === 1 ? [-.23,.35,.26][lane] : [-.05,0,.06][lane];
    const phase = (timeIntoCue/period + (Math.floor(i/3)+.5)/slots + shift)%1;
    const x = lane === 1 ? 1-phase : phase;
    const y = .16 + lane*.33 + .11*Math.sin(x*2*Math.PI+lane*.65);
    sprite.style.left = 100*x+"%";
    sprite.style.top = 100*y+"%";
    sprite.style.opacity = inMotion ? Math.min(1,phase*10,(1-phase)*10) : 1;
    sprite.style.transform = `translate(-50%,-50%) scaleX(${lane === 1 ? -1 : 1})`;
  });
}

function tickSwarm(now) {
  if (!running || !swarm.open || document.hidden) return;
  if (lastFrame) timeIntoCue += Math.min(100,now-lastFrame)*speeds[speedIndex];
  lastFrame = now;
  const cue = replay[cueIndex];
  // Hold long prompts and results for longer at the chosen reading speed.
  const duration = 5400 + (Math.min(380,cue.prompt.length) + cue.outcome.length)*15;
  if (timeIntoCue >= duration) {
    if (cueIndex === replay.length-1) {
      finished = true;
      setRunning(false);
      return;
    }
    showCue(cueIndex+1,true);
  }
  if (animated) drawCue(true);
  frame = requestAnimationFrame(tickSwarm);
}
function setRunning(on) {
  running = on;
  cancelAnimationFrame(frame);
  lastFrame = 0;
  swarm.classList.toggle("paused",!on);
  buttonIcon(playCue,finished?"replay":on?"pause":"play", (finished?"Restart":on?"Pause":"Play")+" swarm replay");
  if (on && !document.hidden) frame = requestAnimationFrame(tickSwarm);
  else if (swarm.open) drawCue(false);
}
function seekCue(index) {
  if (!Number.isInteger(index) || !replay[index]) return;
  showCue(index,false);
  // A manual seek displays the full outcome immediately. Play continues
  // from here without concealing it a second time.
  timeIntoCue = 2300;
  setRunning(false);
}
function toggleSwarm() {
  if (finished) showCue(0,true);
  if (running) timeIntoCue = Math.max(timeIntoCue,2300);
  setRunning(!running);
}
function openSwarm(index=0,paused=false,deep=false) {
  if (swarm.open) return;
  setAuto(false);
  swarmReturn=deep?routeFor(current):location.hash||"#home";
  swarm.showModal();
  if (animated && !paused) {
    showCue(index,true);
    setRunning(true);
  } else seekCue(index);
}
playCue.onclick = toggleSwarm;
byId("previous-cue").onclick = () => seekCue(cueIndex-1);
byId("next-cue").onclick = () => seekCue(cueIndex+1);
cueRange.oninput = () => seekCue(+cueRange.value-1);
byId("speed").onclick = e => {
  speedIndex = (speedIndex+1)%speeds.length;
  const label = speeds[speedIndex]+"×";
  e.currentTarget.textContent = label;
  e.currentTarget.setAttribute("aria-label","Playback speed "+label);
};
byId("swarm-source").onclick = () => {
  if (running) toggleSwarm();
  openReader(replay[cueIndex]);
};
swarm.addEventListener("keydown",e => {
  if (e.defaultPrevented || e.metaKey || e.ctrlKey || e.altKey) return;
  if (e.key === " " && !e.target.closest("button:not(.close)")) toggleSwarm();
  else if (e.target === cueRange) return;
  else if (e.key === "ArrowLeft") seekCue(cueIndex-1);
  else if (e.key === "ArrowRight") seekCue(cueIndex+1);
  else if (e.key === "Home") seekCue(0);
  else if (e.key === "End") seekCue(replay.length-1);
  else return;
  e.preventDefault();
});
swarm.addEventListener("close",() => {
  if (swarm.open) return;
  setRunning(false);
  if (/^#swarm(?:-\d+)?$/.test(location.hash)) {
    try { history.replaceState(null,"",swarmReturn); } catch { location.hash=swarmReturn; }
  }
});
document.addEventListener("visibilitychange",() => {
  if (running && swarm.open && document.hidden) toggleSwarm();
});
function loadSwarmLink() {
  const route=location.hash.match(/^#swarm(?:-(\d+))?$/);
  if(route) {
    const i=Number(route[1]??1)-1;
    if (!replay[i]) return false;
    if (swarm.open) seekCue(i); else openSwarm(i,!!route[1],true);
    return true;
  }
  if (swarm.open) swarm.close();
  return false;
}
loadPage();

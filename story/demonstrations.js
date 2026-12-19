// Interactive illustrations of two examples in the original discussions.
// All coordinates are local to the illustration. Story time never advances.
function cycleExample(node) {
  const names=["Live","Suspect","Trial","Result"];
  let phase=1, external=false;
  node.innerHTML=`<header><h2>${icon("flow")} What keeps a cycle alive?</h2>
      <button data-retain aria-pressed="false"><i></i>Keep a reference to B</button></header>
    <div class="trial">
      <svg class="counts" viewBox="0 0 390 164" role="img" aria-label="Strong references and counts for A and B"></svg>
      <div class="trial-words">
        <div class="mini-tabs" role="group" aria-label="Stages of trial deletion">
          ${names.map((name,i)=>`<button data-phase="${i}">${name}</button>`).join("")}</div>
        <p aria-live="polite"></p>
        <button class="advance-trial"></button>
      </div></div>`;
  const canvas=node.querySelector("svg.counts"), toggle=node.querySelector("[data-retain]");
  const next=node.querySelector(".advance-trial");
  const instructions=()=>{
    if(!phase)return "A local variable points to A. A points to B and B points back to A. Every strong reference adds one to its target’s count.";
    if(phase===1)return "The local variable goes out of scope. A still has one reference from B, so ARC can’t free it. A becomes a candidate for the next cycle check.";
    if(phase===2)return "Temporarily subtract the two internal edges. "+(external?"B still has one reference from outside. That’s a path to A, too.":"Both trial counts are zero. Nothing outside this pair keeps it alive.");
    return external?"B is reachable, and B keeps A alive. Restore both internal counts and leave the objects in place. Turn off the extra reference to try the other case.":
      "There’s no path in from outside. The collector can free both objects together. Keep a reference to B to see when it must leave them alone.";
  };
  function draw(){
    const trial=phase===2, freed=phase===3&&!external;
    const a=phase===0?2:trial||freed?0:1, b=(freed||trial?0:1)+Number(external);
    const box=(name,x,color,count)=>`<g class="object" transform="translate(${x} 70)" color="${color}">
      <path d="M0 9H9V0H77V9H86V66H77V75H9V66H0Z" fill="${freed?"#0c0c2b":"#252046"}" stroke="currentColor" stroke-width="2.6" ${freed?'stroke-dasharray="4 4"':""}/>
      <text x="43" y="36" fill="currentColor" font-size="37">${name}</text>
      <text class="count-text" x="43" y="58" fill="currentColor">${freed?"freed":`rc ${count}`}</text>
    </g>`;
    const root=(name,x,live)=>`<g transform="translate(${x} 0)" opacity="${live?1:.45}">
      <text x="0" y="20" class="count-text" fill="${live?"#f7dd92":"#cfc2ea"}">${name}</text>
      <path d="M0 29V59m-6-6l6 6 6-6" fill="none" stroke="${live?"#f7dd92":"#a397c9"}" stroke-width="3" ${live?"":'stroke-dasharray="4 5"'}/>
      ${live?"":'<path d="M-7 37l14 14M7 37l-14 14" stroke="#ff9d9d" stroke-width="3"/>'}</g>`;
    const color=freed?"#aaa0cc":trial?"#d1d4ef":"#7cfff1";
    canvas.innerHTML=`<g text-anchor="middle" font-family="Jersey,monospace">
      ${root("local",93,!phase)}${root("other",297,external)}
      ${box("A",50,phase===1?"#df9bff":color,a)}${box("B",254,color,b)}
      <g fill="none" stroke="${color}" stroke-width="3" opacity="${trial?.48:freed?.15:1}">
        <path d="M146 92H242m-7-7l7 7-7 7 M244 124H148m7 7-7-7 7-7" ${trial?'stroke-dasharray="6 4"':""}/></g>
      ${trial?'<g font-size="24" fill="#ffb492"><text x="195" y="82">−1</text><text x="195" y="150">−1</text></g>':""}
    </g>`;
    canvas.setAttribute("aria-label",freed?"A and B freed":`${names[phase]}. Count for A is ${a}. Count for B is ${b}.`);
    toggle.setAttribute("aria-pressed",external);
    node.querySelectorAll("[data-phase]").forEach((button,i)=>button.setAttribute("aria-pressed",phase===i));
    node.querySelector(".trial p").textContent=instructions();
    next.innerHTML=["Release the local","Try deleting the links",external?"Restore the links":"Collect the pair","Start again"][phase]+icon(phase===3?"replay":"play");
  }
  node.onclick=event=>{
    const button=event.target.closest("button");
    if(!button)return;
    setAuto(false);
    if(button===toggle)external=!external;
    else if(button===next)phase=(phase+1)%4;
    else phase=Number(button.dataset.phase);
    chime([330+phase*82,external?784:523]);
    draw();
  };
  draw();
}

function orderExample(node){
  const tasks=[["A",500,"#ffb47f"],["B",20,"#82fff0"],["C",80,"#c8abff"],["D",40,"#ffe282"]];
  const ready=tasks.slice().sort((a,b)=>a[1]-b[1]);
  const timeline=[0,20,40,80,500];
  const chip=([name,duration,color])=>`<b style="--chip:${color}" data-arrival="${duration}">${name}</b>`;
  node.innerHTML=`<header><h2>${icon("clock")} When can the writer start?</h2><button class="race-start">${icon("play")}Run four jobs</button></header>
    <div class="race-grid">
      <div class="race-input">${tasks.map(task=>`<div style="--chip:${task[2]};--length:${task[1]/5}%">${chip(task)}<i><span></span></i><small>${task[1]} ms</small></div>`).join("")}</div>
      <div class="race-output">
        <div role="group"><span>Input order</span>${tasks.map(chip).join("")}</div>
        <div role="group"><span>Completion order</span>${ready.map(chip).join("")}</div>
        <p aria-live="polite"></p>
      </div>
    </div>
    <div class="race-points" role="group" aria-label="Time in the four-job example">
      ${timeline.map(t=>`<button data-ms="${t}">${t} ms</button>`).join("")}
    </div>`;
  const run=node.querySelector(".race-start");
  let request=0, start, paused=0;
  const frames=[...node.querySelectorAll(".race-input i span")];
  const output=[...node.querySelectorAll(".race-output div")];
  const txt=node.querySelector(".race-output p");
  let last=-1;
  function show(ms) {
    for (let i=0;i<frames.length;i++) frames[i].style.width=Math.min(ms,tasks[i][1])/5+"%";
    const key=timeline.findLastIndex(t=>t<=ms);
    if(last===key)return;
    last=key;
    for(const [i,row] of output.entries()){
      const count=i===1?key:key===4?4:0;
      row.querySelectorAll("b").forEach((b,j)=>b.classList.toggle("arrived",j<count));
      row.setAttribute("aria-label",(i===1?"Completion order":"Input order")+" output "+(count?(i===1?ready:tasks).slice(0,count).map(t=>t[0]).join(", "):"empty"));
    }
    for(const b of node.querySelectorAll("[data-ms]")) b.setAttribute("aria-pressed",Number(b.dataset.ms)===timeline[key]);
    txt.textContent=["All four decoders start. No records are ready.","B is ready. Waiting for A would cost the writer another 480 ms.","B and D can be written. A is still decoding.","Three records can be written. In input order all three are still waiting for A.","A finishes. Both approaches can now deliver all four records. Only their order differs."][key];
  }
  function stop(pause=false){
    cancelAnimationFrame(request); request=0;
    paused=pause?performance.now()-start:0;
    run.innerHTML=icon("play")+(paused?"Resume jobs":"Run four jobs");
  }
  function tick(now) {
    if(!node.isConnected||!animated||document.hidden){stop(true);return}
    // Give each completion a beat. The widths above retain the actual
    // proportions from the example, including A's 500 ms duration.
    const progress=Math.max(0,Math.min(4,(now-start)/1150));
    const i=Math.floor(progress);
    show(i===4?500:timeline[i]+(timeline[i+1]-timeline[i])*(progress-i));
    if(progress===4)stop();
    else request=requestAnimationFrame(tick);
  }
  run.onclick=()=>{
    setAuto(false);
    if(request){stop(true);return}
    if(!animated){stop();show(timeline[(last+1)%5]);return}
    start=performance.now()-paused;
    paused=0;
    run.innerHTML=icon("pause")+"Pause jobs";
    request=requestAnimationFrame(tick);
  };
  node.querySelector(".race-points").onclick=e=>{
    const button=e.target.closest("[data-ms]");
    if(!button)return;
    setAuto(false);stop();show(+button.dataset.ms);
  };
  show(80);
}

const demos={
  "web-37":["Cycle check",cycleExample],
  parmap:["Four jobs",orderExample]
};
function examplesInMotion(step) {
  const demo=demos[step.record];
  if(!demo)return;
  const [title,draw]=demo;
  const element=document.createElement("section");
  element.className="experiment";
  element.dataset.demo=title;
  element.setAttribute("aria-label",title);
  draw(element);
  if(step.record==="parmap")action.prepend(element);
  else action.append(element);
}

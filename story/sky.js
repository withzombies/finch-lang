// Six paths form one bird. The nodes and edges are independent SVG/DOM
// geometry, so every feature can be inspected at the point it was decided.
const design=byId("design");
const featureList=designs.flatMap((group,g)=>group.features.map(f=>({...f,group:g})));
const featureByKey=key=>featureList.find(f=>f.key===key);
const starPoints=[[[415,116],[451,91],[496,96],[531,126],[578,148],[526,159],[491,194],[450,173],[411,168],[456,132],[495,133]],[[390,142],[359,85],[307,45],[233,18],[263,65],[214,50],[253,102],[304,114],[317,81],[352,144],[378,181]],[[319,165],[269,132],[211,89],[130,64],[47,36],[89,99],[143,129],[184,158],[242,168],[275,198],[201,124]],[[311,211],[254,231],[193,202],[139,175],[89,150],[33,127],[84,192],[144,220],[194,242],[232,264],[272,267]],[[449,207],[413,257],[349,296],[278,301],[238,308],[312,252],[349,220],[381,240],[352,262],[416,202],[472,226]],[[189,275],[144,289],[83,302],[26,322],[97,337],[54,383],[134,357],[177,339],[203,309],[141,324],[50,345]]].flat();
const constellations=[
  "0 1 2 3 4 5 6 7 8 0 | 0 9 10 3 5 10 2 | 9 7 5",
  "11 12 13 14 15 16 17 18 20 21 11 | 13 15 19 12 20 | 19 18 15 17 | 0 11 20 | 21 8 11",
  "22 23 24 25 26 27 28 29 30 31 22 | 27 25 32 23 30 22 | 28 32 29 | 20 22 21 | 24 32 30 | 17 23 18",
  "33 34 35 36 37 38 39 40 41 42 43 33 | 39 37 40 35 29 | 41 35 30 | 34 42 55 41 | 33 31 34 43 | 28 36",
  "44 54 45 46 47 48 43 49 50 51 52 49 | 53 44 45 51 53 50 21 | 44 7 53 8 | 6 54 | 33 50 22 | 46 52 47",
  "55 56 57 58 65 60 61 62 63 55 | 55 64 57 59 58 | 59 61 64 56 | 59 62 | 41 56 | 42 63 48 62"
];
const starEdges=constellations.flatMap(p=>p.split(" | ").flatMap(chain=>{
  const indexes=chain.split(" ").map(Number);
  return indexes.slice(1).map((n,i)=>[indexes[i],n]);
}));
// Project the hand-drawn bird onto non-overlapping touch targets. Start with
// a coarse layout, swap pairs to reduce displacement and slide each star as
// close as possible to its original position while keeping the gap.
const chartLayouts=new Map();
function starLayout(width) {
  if(chartLayouts.has(width))return chartLayouts.get(width);
  const step=Math.max(26,Math.floor(width*.045));
  const cols=Math.max(1,Math.floor(width/step));
  const height=Math.max(width*404/600,Math.ceil(110/cols)*step);
  const rows=Math.floor(height/step);
  const ideal=starPoints.map(([x,y])=>[x*width/600,y*height/404]);
  const cells=Array.from({length:cols*rows},(_,i)=>[(i%cols+.5)*width/cols,(Math.floor(i/cols)+.5)*height/rows]);
  const cost=(i,[x,y])=>i>=ideal.length?0:(ideal[i][0]-x)**2+(ideal[i][1]-y)**2;
  for(let round=0;round<16;round++){
    let changed=false;
    for(let i=0;i<ideal.length;i++){
      let best=i,improvement=.01;
      for(let j=i+1;j<cells.length;j++) {
        const diff=cost(i,cells[i])+cost(j,cells[j])-cost(i,cells[j])-cost(j,cells[i]);
        if(diff>improvement){best=j;improvement=diff}
      }
      if(best!==i){
        [cells[best],cells[i]]=[cells[i],cells[best]];
        changed=true;
      }
    }
    if(!changed)break;
  }
  const points=cells.slice(0,ideal.length);
  for(let round=0;round<6;round++){
    for(const [i,point] of points.entries())for(const axis of [0,1]){
      let low=step/2,high=(axis?height:width)-step/2;
      for(const other of points) {
        if(other===point||Math.abs(other[1-axis]-point[1-axis])>=step-.51)continue;
        if(other[axis]<point[axis])low=Math.max(low,other[axis]+step-.5);
        else high=Math.min(high,other[axis]-step+.5);
      }
      point[axis]=Math.min(high,Math.max(low,ideal[i][axis]));
    }
  }
  const layout={points,height,size:step-1};
  if(chartLayouts.size>12)chartLayouts.clear();
  chartLayouts.set(width,layout);
  return layout;
}
function spaceStars(field) {
  const width=Math.floor(field.getBoundingClientRect().width);
  if(!width)return;
  const {points,height,size}=starLayout(width);
  field.style.height=height+"px";
  field.style.setProperty("--star-size",size+"px");
  field.querySelector("svg").setAttribute("viewBox",`0 0 ${width} ${height}`);
  field.querySelectorAll("[data-star]").forEach((button,i)=>{
    const [x,y]=points[i];
    button.style.left=x+"px";button.style.top=y+"px";
  });
  field.querySelectorAll("[data-edge]").forEach((line,k)=>{
    const [i,j]=starEdges[k];
    line.setAttribute("d",`M${points[i].join(" ")}L${points[j].join(" ")}`);
  });
}
window.addEventListener("resize",()=>document.querySelectorAll(".star-field").forEach(spaceStars));
const moments=[...new Set(featureList.flatMap(f=>[f.opened,f.at,f.revision?.at]).filter(Number.isInteger))].sort((a,b)=>a-b);
const lastMoment=moments.at(-1);
const skyRange=byId("sky-range");
const selectStar=byId("find-star");
const skyPlay=byId("sky-play");
const toMoment=t=>Math.max(0,moments.findLastIndex(m=>m<=t));
const stageAt=(f,t)=> t>=f.at ? "set" : t>=f.opened ? "open" : "later";
const tally=t=>featureList.filter(f=>t>=f.at).length;
const colors=["#ffd37f","#b4a0ff","#ff9571","#61e4db","#ff769a","#a1b8ff"];
let activeStar, skyAt, skyInterval, skyReturn;

function starField(t,focus="",delay=false) {
  const states=featureList.map(f=>stageAt(f,t));
  const edges=starEdges.map(([i,j])=>{
    const [x,y]=starPoints[i], [a,b]=starPoints[j];
    const live=states[i]==="set"&&states[j]==="set";
    const lit=states[i]!=="later"||states[j]!=="later";
    return `<path data-edge="${i} ${j}" d="M${x} ${y}L${a} ${b}" stroke="${live?colors[featureList[i].group]:lit?"#8cc3fc":"#a79ddb"}" opacity="${live?.86:lit?.56:.32}" stroke-width="${live?2.2:1.55}" />`;
  }).join("");
  const dots=featureList.map((f,i)=>{
    const [x,y]=starPoints[i];
    const revised=t>=f.revision?.at;
    const label=escapeText(f.name)+" · "+(revised?"Revised":({set:"Specified",open:"Open",later:"Undecided"})[states[i]]);
    const featured=f.key===focus;
    const order=briefStars.findIndex(row=>row.includes(f.key));
    return `<button data-star="${f.key}" tabindex="${(focus?featured:i===0)?0:-1}" data-state="${states[i]}" data-revised="${revised}" aria-label="${label}" title="${label}" aria-pressed="${featured}"
      style="left:${x/6}%;top:${y/4.04}%;--tint:${colors[f.group]};--arrival:${delay&&order>=0?order*.12:0}s">
      ${icon("star")}<span></span></button>`;
  }).join("");
  return `<div class="star-field" role="group" aria-label="Finch feature stars. Use arrow keys to move and Enter to select."><svg viewBox="0 0 600 404" aria-hidden="true">${edges}</svg>${dots}</div>`;
}

// A single tab stop for the constellation. Keep directions aligned with the
// current drawing, including the more widely spaced mobile arrangement.
document.addEventListener("keydown",event=>{
  const star=event.target.closest("[data-star]");
  if(!star||event.altKey||event.ctrlKey||event.metaKey)return;
  const direction={ArrowLeft:[-1,0],ArrowRight:[1,0],ArrowUp:[0,-1],ArrowDown:[0,1]}[event.key];
  if(!direction)return;
  event.preventDefault();
  manualReading();playSky(false);
  const [x,y]=direction;
  const stars=Array.from(star.parentElement.querySelectorAll("[data-star]"));
  let best,score=Infinity;
  for(const target of stars){
    const dx=target.offsetLeft-star.offsetLeft,dy=target.offsetTop-star.offsetTop;
    const forward=x*dx+y*dy,side=Math.abs(y*dx-x*dy);
    if(forward<=0)continue;
    const cost=forward+side*2+side*side/forward;
    if(cost<score){score=cost;best=target}
  }
  if(best){
    for(const target of stars)target.tabIndex=target===best?0:-1;
    best.focus();
  }
},true);

function briefView(step,human,reply) {
  const clock=step.chartTime;
  const added=featureList.filter(f=>f.record==="decisions");
  const questions=featureList.filter(f=>stageAt(f,clock)==="open");
  const lead=step.prompt.split("\n")[0];
  const lines=step.prompt.split("\n").slice(2).map((line,i)=>{
    const features=briefStars[i].map(featureByKey);
    const names=features.map(f=>f.name).join(" · ");
    return `<li><button class="brief-line" data-pins="${briefStars[i].join(" ")}" title="${escapeText(names)}">
      ${icon("star")}<span>${inline(line.replace(/^- /,""))}</span></button></li>`;
  }).join("");
  action.innerHTML=`<div class="design-brief">
    <section class="brief-paper">
      <div class="prior-heading">${character("ryan")}<h2>Ryan</h2><span>First design brief</span></div>
      <blockquote>${inline(lead)}<ol>${lines}</ol></blockquote>
    </section>
    <aside class="brief-map">
      <div class="atlas-heading"><span>${icon("constellation")} Finch takes shape</span>
        <button id="all-stars" aria-haspopup="dialog" title="Open constellation">${icon("full")} Explore</button></div>
      ${starField(clock,"",true)}
      <div class="brief-legend"><span>${tally(clock)} specified</span><span>${questions.length} open</span><span>${featureList.length-tally(clock)-questions.length} to come</span></div>
      <div class="pin-note" aria-live="polite"><strong>${added.length} decisions in one prompt</strong><p>Follow a line of the prompt or pick a star to see how it shaped Finch.</p></div>
    </aside></div>${reply}`;
  const area=action.querySelector(".brief-map");
  spaceStars(area.querySelector(".star-field"));
  function highlight(keys) {
    const f=featureByKey(keys[0]);
    if(!f)return;
    area.querySelectorAll("[data-star]").forEach(node=>node.setAttribute("aria-pressed",keys.includes(node.dataset.star)));
    action.querySelectorAll(".brief-line").forEach(node=>node.classList.toggle("active",node.dataset.pins.split(" ").includes(f.key)));
    const settled=f.at<=clock;
    area.querySelector(".pin-note").innerHTML=`<strong>${f.name} <small>${settled?"Specified":"Open question"}</small></strong>
      <p>${settled?inline(f.rule):"Still to decide. Follow this question into the discussion with Astra."}</p>`;
  }
  for (const el of action.querySelectorAll("[data-pins],[data-star]")) {
    const keys=(el.dataset.pins??el.dataset.star).split(" ");
    el.onpointerenter=el.onfocus=()=>highlight(keys);
    el.onclick=()=>openDesign(clock,keys[0]);
  }
  byId("all-stars").onclick=()=>openDesign(clock,"parallel");
}

function updateSky(step) {
  const button=byId("sky-progress");
  button.hidden=step.chapter!==1;
  if(button.hidden)return;
  button.innerHTML=icon("constellation")+`<b>${tally(step.chartTime)} / ${featureList.length}</b> <span>specified</span>`;
  button.title="Open the design constellation at this point";
  button.setAttribute("aria-label",button.textContent.trim()+". Open the constellation.");
  button.onclick=()=>openDesign(step.chartTime,step.feature??featureList.find(f=>f.record===step.record||f.revision?.record===step.record)?.key);
}

function touched(t) {
  const tick=moments[toMoment(t)];
  return featureList.find(f=>f.revision?.at===tick||f.at===tick)??featureList.find(f=>f.opened===tick);
}
function showStar() {
  const f=activeStar, state=stageAt(f,skyAt);
  const revision=f.revision && skyAt>=f.revision.at;
  const choice=revision?f.revision:f;
  const opened=state!=="later", specified=state==="set";
  const agent=choice.asked?chapters[recordById(choice.asked).chapter].source:"Ryan";
  const discussion=stepFor(choice.record);
  const scene=story[discussion];
  const previous=choice.agent?`<div class="star-speech"><h4>${agent} · Proposal</h4><p>${inline(choice.agent)}</p></div>`:"";
  const prompt=specified?`<div class="star-speech mine"><h4>Ryan</h4>${markdown(scene.prompt)}</div>`:"";
  const timeline=f.revision?`<div class="revisions"><button data-time="${f.at}" aria-pressed="${specified&&!revision}">First decision</button><button data-time="${f.revision.at}" aria-pressed="${!!revision}">Revision</button></div>`:"";
  const summary=specified?inline(choice.rule):opened?"The design was still open at this point.":"This part of the design comes up later.";
  const source=specified ? `<div class="feature-actions"><button data-step="${discussion}">Go to exchange ${icon("play")}</button>
    <button data-proposal="${choice.record}">Transcript</button></div>` : `<div class="feature-actions"><button data-time="${f.at}">Show decision · ${elapsed(f.at)} ${icon("play")}</button></div>`;
  byId("star-content").innerHTML=`<div class="star-meta">${designs[f.group].name} · ${specified?(revision?"Revised":"Specified")+" at "+elapsed(choice.at):opened?"Open":"Undecided"}</div>
    <h3>${escapeText(f.name)}</h3>${timeline}<p class="star-rule">${summary}</p>${source}
    ${opened && (specified || (choice.asked && (recordById(choice.asked).replies.at(-1).elapsed??0)<=skyAt))?previous:""}
    ${specified?comparison(choice.record):""}${prompt}`;
  selectStar.value=f.key;
  byId("star-panel").scrollTop=0;
}

function drawSky(t,key,link=true) {
  skyAt=Math.max(0,Math.min(t,lastMoment));
  activeStar=featureByKey(key)??touched(skyAt)??featureList[0];
  const i=toMoment(skyAt);
  skyRange.value=i;
  skyRange.setAttribute("aria-valuetext",elapsed(skyAt)+" elapsed, "+tally(skyAt)+" features specified");
  byId("sky-prev").disabled=!i;
  byId("sky-next").disabled=skyAt>=lastMoment;
  byId("sky-total").textContent=`${tally(skyAt)} / ${featureList.length} specified`;
  byId("sky-time").textContent=elapsed(skyAt)+" elapsed";
  byId("sky-field").innerHTML=starField(skyAt,activeStar.key);
  spaceStars(byId("sky-field").querySelector(".star-field"));
  byId("sky-groups").innerHTML=designs.map((group,index)=>`<button data-group="${index}" aria-pressed="${activeStar.group===index}" style="--tint:${colors[index]}">
    ${icon("star")}${group.name}<span>${group.features.filter(f=>f.at<=skyAt).length}/${group.features.length}</span></button>`).join("");
  showStar();
  if(link) {
    const path=`#feature-${activeStar.key}${skyAt===lastMoment?"":"~"+skyAt}`;
    try { history.replaceState(null,"",path); } catch {}
  }
}
function playSky(on) {
  clearInterval(skyInterval); skyInterval=null;
  buttonIcon(skyPlay,on?"pause":"play",on?"Pause design changes":"Play design changes");
  if(!on)return;
  if(skyAt>=lastMoment)drawSky(0);
  skyInterval=setInterval(()=>{
    const next=moments[toMoment(skyAt)+1];
    if (next==null || document.hidden || !design.open || archive.open) return playSky(false);
    drawSky(next);
    if(skyAt>=lastMoment)playSky(false);
  },950);
}
function openDesign(t=story[current]?.chartTime??lastMoment,key,deep=false) {
  setAuto(false); playSky(false);
  if(!design.open){
    skyReturn=deep?routeFor(current):location.hash||"#home";
    design.showModal();
  }
  drawSky(t,key);
  design.querySelector(".atlas").scrollTop=0;
}
function loadSkyLink() {
  const match=location.hash.match(/^#feature-([a-z-]+)(?:~(\d+))?$/);
  if(location.hash==="#constellation"){openDesign(lastMoment,"parallel",true);return true}
  if(match && featureByKey(match[1])){openDesign(match[2]?+match[2]:lastMoment,match[1],true);return true}
  if(design.open)design.close();
  return false;
}
selectStar.innerHTML=designs.map(g=>`<optgroup label="${g.name}">${g.features.map(f=>`<option value="${f.key}">${f.name}</option>`).join("")}</optgroup>`).join("");
skyRange.max=moments.length-1;
skyRange.oninput=()=>{playSky(false);drawSky(moments[+skyRange.value])};
selectStar.onchange=()=>{playSky(false);drawSky(skyAt,selectStar.value)};
skyPlay.onclick=()=>playSky(!skyInterval);
byId("sky-prev").onclick=()=>{playSky(false);drawSky(moments[Math.max(0,toMoment(skyAt)-1)])};
byId("sky-next").onclick=()=>{playSky(false);drawSky(moments[toMoment(skyAt)+1]??lastMoment)};
design.addEventListener("click",event=>{
  const button=event.target.closest("button");
  if(!button||button===skyPlay)return;
  const {star,time,group}=button.dataset;
  playSky(false);
  if(star||group!=null) {
    const key=star??designs[+group].features[0].key;
    drawSky(skyAt,key);
    if(event.detail===0)design.querySelector(`[data-star="${key}"]`).focus({preventScroll:true});
    if(innerWidth<=800) byId("star-panel").scrollIntoView({block:"start",behavior:animated?"smooth":"instant"});
    chime();
  }
  if(time!=null)drawSky(+time,activeStar.key);
});
design.addEventListener("close",()=>{
  playSky(false);
  if(location.hash.startsWith("#feature-")||location.hash==="#constellation"){
    try{history.replaceState(null,"",skyReturn)}catch{}
  }
});
document.addEventListener("visibilitychange",()=>{if(document.hidden && skyInterval)playSky(false)});

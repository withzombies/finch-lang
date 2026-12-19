// Review editions of the actual report in the middle of the swarm story.
// Selecting a later edition explores the document without moving the main clock.
const proofIndex=story.findIndex(step=>step.verification);
const editions=verification.revisions;
const ledger=byId("ledger");
const paper=byId("paper");
const editionSelect=byId("edition");
const sectionSelect=byId("section-jump");
const proofHash=(v,i)=>!v&&!i?"#verification":`#verification-${v+1}-${i+1}`;
function proofCoordinates(){
  const match=location.hash.match(/^#(?:tour\/)?verification-(\d+)-(\d+)$/);
  const v=Number(match?.[1])-1, i=Number(match?.[2])-1;
  return editions[v]?.issues[i]?[v,i]:[0,0];
}

function addProofLink([v,i]){
  const revision=editions[v], issue=revision.issues[i];
  action.insertAdjacentHTML("beforeend",`<a class="report-jump" href="${proofHash(v,i)}">
    ${icon("shield")}<span><strong>Verification report · ${elapsed(revision.at)}</strong>${inline(issue.title)}</span>
    ${icon("play")}</a>`);
  action.querySelector(".report-jump").addEventListener("click",event=>{
    if(event.altKey||event.metaKey||event.ctrlKey||event.shiftKey)return;
    event.preventDefault();
    setAuto(false);
    detours.push({from:current,to:proofIndex,short:touring()});
    try { history.pushState(null,"",event.currentTarget.hash); loadPage(); }
    catch { location.hash=event.currentTarget.hash; }
  });
}

function renderFindings(v,i) {
  const revision=editions[v], issue=revision.issues[i];
  const related=stepFor(revision.step);
  const [one,two,oldValue,newValue]=issue.trace;
  const first=one.startsWith("let ")?highlightCode(one):escapeText(one);
  action.innerHTML=`<div class="proof-browser">
    <div class="proof-meta"><h2>${icon("shield")} Eight revisions</h2>
      <span>Elapsed time when each revision was saved</span></div>
    <div role="group" aria-label="Choose a report revision" class="proof-track">
      ${editions.map((edition,index)=>`<button data-edition="${index}" aria-pressed="${index===v}">
        <small>${elapsed(edition.at)}</small><i></i>${edition.label}</button>`).join("")}
    </div>
    <div class="proof-card">
      <div class="choose-finding" role="group" aria-label="Cases in this revision">
        ${revision.issues.map((item,k)=>`<button data-finding="${k}" aria-pressed="${i===k}">${escapeText(item.tab)}</button>`).join("")}
      </div>
      <div class="finding" aria-live="polite" aria-atomic="true">
        <div class="explanation">
          <small>${escapeText(issue.method)}</small>
          <h3>${inline(issue.title)}</h3>
          <p>${inline(issue.problem)}</p>
          <p><b>What changed</b> ${inline(issue.fix)}</p>
        </div>
        <figure class="test-trace">
          <figcaption>${icon("terminal")} Simplified trace</figcaption>
          <pre><code>${first}
${escapeText(two)}</code></pre>
          <div class="fault"><small>${icon("bug")} Before</small><code>${escapeText(oldValue)}</code></div>
          <div class="fixed"><small>${icon("shield")} After</small><code>${escapeText(newValue)}</code></div>
        </figure>
      </div>
      <div class="finding-foot">
        <button class="report-link" data-paper="${v}" data-case="${i}" aria-haspopup="dialog">${icon("book")}Read this finding</button>
        <button class="quiet" data-step="${related}">${icon("replay")}${escapeText(story[related].title)}</button>
      </div>
    </div>
    <div class="proof-counts">
      <span>${revision.harnesses} Kani harnesses</span><span>${revision.checks} direct CBMC proofs</span>
      <button data-paper="${v}" aria-haspopup="dialog">Full report · ${revision.sha} ${icon("file")}</button>
    </div>
    <p class="proof-note">The workspace table counts all test harnesses. The direct proofs are the subset checked symbolically within specified bounds.${v===7?" The pipeline chapter lists its own 13 proofs and 16 tests per Miri model separately.":""}</p>
  </div>`;
  action.querySelector(".proof-browser").onclick=event=>{
    const button=event.target.closest("button");
    if(!button||button.dataset.step!=null)return;
    setAuto(false);
    const {edition,finding,paper,case:which}=button.dataset;
    if (paper!=null) {
      showPaper(+paper,which==null?null:+which);
      return;
    }
    const next=edition==null?v:+edition, focus=finding==null?0:+finding;
    const hash=touring()?"#tour/"+proofHash(next,focus).slice(1):proofHash(next,focus);
    const keyboard=button.matches(":focus-visible");
    try { history.replaceState(null,"",hash); } catch { location.hash=hash; }
    renderFindings(next,focus);
    const pressed=action.querySelector(edition==null?"[data-finding][aria-pressed=true]":"[data-edition][aria-pressed=true]");
    if(keyboard)pressed.focus({preventScroll:true});
    chime([440+next*30,660+focus*60]);
  };
}

const paperText=v=>editions[v].rows.map(line=>verification.lines[line]).join("\n");
editionSelect.innerHTML=editions.map((edition,i)=>`<option value="${i}">${i+1}. ${edition.label} · ${elapsed(edition.at)}</option>`).join("");
function goToSection(n) {
  const section=paper.querySelectorAll("section")[n];
  sectionSelect.value=String(n);
  paper.scrollTop=n===0?0:Math.max(0,section.offsetTop-14);
}
function showPaper(v,i) {
  const edition=editions[v], issue=edition.issues[i];
  const segments=[];
  let fenced=false, selected=0;
  for(const [idx,row] of edition.rows.entries()) {
    const line=verification.lines[row];
    if(!fenced&&/^#{1,6}\s/.test(line)) {
      segments.push({label:line.replace(/^#+\s+/,"").replace(/[\x60*]/g,""),level:line.indexOf(" "),body:[]});
    }
    if(line.startsWith("```"))fenced=!fenced;
    segments.at(-1).body.push(line);
    if(issue&&issue.line===idx)selected=segments.length-1;
  }
  sectionSelect.innerHTML=segments.map(({label},n)=>`<option value="${n}">${n?escapeText(label):"From the beginning"}</option>`).join("");
  editionSelect.value=String(v);
  paper.innerHTML=`<div class="paper-source">docs/verification-report.md · ${edition.sha} · ${elapsed(edition.at)} elapsed</div>`+
    segments.map(({body,level},n)=>`<section class="heading-${level}"${issue&&selected===n?' data-evidence="true"':""}>${markdown(body.join("\n"),false,Math.min(6,level+2))}</section>`).join("");
  if(!ledger.open)ledger.showModal();
  goToSection(selected);
  if(issue) {
    const passage=Array.from(paper.querySelectorAll("[data-evidence] p,[data-evidence] tr"))
      .find(el=>el.textContent.includes(issue.evidence.replaceAll("|","").trim()));
    if(passage){
      passage.classList.add("evidence-text");
      const diff=passage.getBoundingClientRect().top-paper.getBoundingClientRect().top;
      if(diff>paper.clientHeight*.38)paper.scrollTop+=diff-64;
    }
  }
}
editionSelect.onchange=()=>showPaper(Number(editionSelect.value),null);
sectionSelect.onchange=()=>goToSection(Number(sectionSelect.value));
byId("save-report").onclick=()=>{
  const v=Number(editionSelect.value);
  const blob=new Blob([paperText(v)],{type:"text/markdown;charset=utf-8"});
  const tempLink=document.createElement("a");
  tempLink.download="verification-report-"+editions[v].sha+".md";
  tempLink.href=URL.createObjectURL(blob);
  tempLink.click();
  setTimeout(()=>URL.revokeObjectURL(tempLink.href),1500);
};

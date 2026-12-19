// A paper trail, kept in speaking order. The narration above the conversation
// is editorial. The conversation itself comes from the collected exchanges.
const stepFor = id => story.findIndex(step=>step.record===id || step.lead===id);
const speechName = step => step.followup || (step.chapter===0 && /^(Show |Explain |In a |In this |Walk through |Sketch |Design |Write |How could a native |How could a new )/.test(step.prompt)) ? "Follow-up" : "Ryan";

function sectionText(text, heading) {
  const lines = text.trim().split("\n");
  const start = lines.findIndex(line=>line.startsWith(heading));
  if (start<0) return "";
  const following = lines.slice(start+1).findIndex(line=>/^## /.test(line));
  return lines.slice(start,following<0?undefined:start+1+following).join("\n").trim();
}

// Keep the actual question or recommendation on screen. Extra context for a
// specific answer comes from the relevant passage, not a newly invented prompt.
function recap(step, body) {
  const raw=body.replace(/\n+Run \/swarm board.*$/,"").trim();
  const id=step.record;
  if (id==="review-2") return raw.split("\n").filter(l=>/^\*\*(1\. Unbounded|2\. Timeout)/.test(l)).join("\n\n");
  if (id==="yes") return raw.slice(raw.lastIndexOf("\n1. **")+1);
  if (id==="a-27") return sectionText(raw,"## 2. ");
  if (id==="a-65") return [raw.split("## 1.")[0].trim(),step.context].join("\n\n");
  if (["a-13","a-18","a-25"].includes(id)) return sectionText(raw,"## 1. ");
  if (id==="web-37" || id==="web-39") {
    const needle=id==="web-37"?"Bacon-Rajan":"Static acyclicity filtering";
    return raw.split(/\n/).filter(line=>line.includes(needle)).join("\n\n")||step.context;
  }
  if (step.context) {
    const line=raw.split("\n\n").find(s=>s.includes(step.context));
    if (line && line.length<940 && !line.startsWith("```")) return line;
    return step.context;
  }
  if (raw.length<930) return raw;
  // Avoid cutting a listing in two or quoting a heading with no content.
  const blocks=raw.split(/(```[^]*?```)/).flatMap((s,i)=>i%2?[s]:s.split(/\n\n+/))
    .map(s=>s.trim()).filter(Boolean);
  const prose=blocks.filter(s=>s.length<820&&!/^(?:#|---|```|\||>\s|I've (?:updated|recorded|added|documented)|Updated the |All \d+ |The book builds)/.test(s));
  const questions=prose.filter(p=>p.endsWith("?")||p.endsWith("?**")||/recommend|my preference|I'd (choose|favor|lean|propose|suggest)/i.test(p));
  const direct=questions.at(-1)??prose.at(-1);
  const first=prose.find(s=>s!==direct && s.length>68 && s.length<330);
  return [first,direct].filter(Boolean).join("\n\n") || blocks.slice(0,2).join("\n\n");
}

function priorView(step,entry) {
  if (entry.form || entry.artifact || !step.prior && !step.asked) return "";
  const source=recordById(step.lead??step.asked??step.prior);
  if(!source?.replies.length)return "";
  const selected=step.previous ?? (step.record==="whole-site" ? 0 : source.replies.length-1);
  const reply=source.replies[selected];
  const isReply=step.asked || step.chapter===1 || step.chapter===0 && step.record!=="web-1" ||
    /^(yes|ah |it.s |we should|nice |that |oh |maybe |what |do |add |i feel|I think|why |how |for |this |great|let.s |ideally)/i.test(step.prompt);
  if (!isReply && step.chapter===2) return "";
  // Only carry an implementation update forward when Ryan is actually
  // answering it. Concurrent workers often reported on unrelated subjects.
  const reference=story[stepFor(source.id)];
  const useDigest=reference?.digest&&!step.asked;
  if (step.chapter===2 && !step.asked && !related.has(step.record)) return "";
  const prev=useDigest?reference.digest.split("\n\n")[0]:recap(step,reply.text);
  const label=chapters[source.chapter].source;
  const link=step.lead ? `<button data-proposal="${source.id}" class="source-link">Full exchange</button>` :
    `<button data-step="${stepFor(source.id)}" class="source-link">Previous exchange</button>`;
  return `<section class="prior-agent">
    <div class="prior-heading">${character("bot")}<h2>${label}<small>${step.lead?elapsed(reply.elapsed):useDigest?"Earlier · summary":"Earlier"}</small></h2>${link}</div>
    <div class="message">${markdown(prev)}</div>
    ${useDigest?`<button class="prior-source" data-proposal="${source.id}">Full earlier exchange</button>`:
       prev.trim()!==reply.text.trim()?`<details><summary>Full earlier reply</summary><div class="message">${markdown(reply.text)}</div></details>`:""}
  </section>`;
}

const related=new Set(["continue","approval","backfill","reader","seamless","proofs","assembly","proof-log",
  "batteries","transport","tls","archiver","no-cap","http-guide","lint","disk","stream-speed","pipeline",
  "memory","par-style","queue","worklist-call","oneTBB","report","showcase"]);
function shortReply(step,entry,agent) {
  const count=entry.replies.length;
  const from=entry.replies[0]?.elapsed;
  const to=entry.replies.at(-1)?.elapsed;
  const times=from==null?"":count>1?` · ${elapsed(from)}–${elapsed(to)}`:` · ${elapsed(to)}`;
  const label=entry.chapter===0?"Summary":count>1?`${count} updates · summary`:"Summary";
  const original=entry.id==="web-6"?`<blockquote class="exact-words">“${inline(step.answer)}”</blockquote>`:"";
  const details=entry.chapter===0?`<details class="web-answer"><summary>Full Gemini reply</summary>
     <div class="message">${markdown(entry.replies[0].text)}</div></details>`:
     `<button data-proposal="${entry.id}" class="show-replies">${icon("book")}${count>1?"Read all "+count+" updates":"Full Gemini reply"}</button>`;
  return `<div class="dialogue right agent-reply digest">
    <div class="talker">${character("bot")}</div>
    <div class="bubble"><h2>${agent}<small>${label}${times}</small></h2>
      <div class="message verbatim">${markdown(step.digest)}${original}</div>${details}</div></div>`;
}

function replyView(entry,agent,reply,i) {
  const stamp=reply.elapsed==null ? "" : elapsed(reply.elapsed);
  const title=entry.id==="brief"?"Suggested prompt":stamp;
  const next=entry.thread==="review"&&reply.text.search(/\n(?:---\s*)?## (?:Finding (?:15|17|18) |[1-8] of 8 —)/);
  const separate=next>0;
  const main=separate?reply.text.slice(0,next):reply.text;
  const proposal=separate?reply.text.slice(next).trim().replace(/^---\s*/,""):"";
  const later=proposal?`<details class="following-case"><summary>${inline(proposal.split("\n")[0].replace(/^#+\s*/,""))}</summary>
    <div class="message">${markdown(proposal)}</div></details>`:"";
  return bubble("bot",agent,main,title,"",true)
    .replace("</blockquote>",()=>"</blockquote>"+later)
    .replace('class="dialogue right"','class="dialogue right agent-reply" data-response="'+i+'"');
}

function agentThread(entry, agent, start=0) {
  if (!entry.replies.length) return "";
  const end=entry.replies.length-1;
  const replies=entry.replies;
  const main=replyView(entry,agent,replies[end],end);
  if (end===0 || end===start) return main;
  const first=replies.slice(start,end).map((r,i)=>replyView(entry,agent,r,i+start)).join("");
  if (entry.chapter===1 && !replies[end].progress && replies.slice(0,end).every(r=>r.progress)) {
    return `<details class="updates"><summary>${end} progress ${end===1?"update":"updates"} from ${agent}</summary>
      <div>${first}</div></details>` + main;
  }
  return first+main;
}

function exampleView(id) {
  const exhibit=examplesByRecord[id];
  if(!exhibit)return "";
  const tabs=exhibit.panels.map((panel,i)=>`<button data-snapshot="${i}" aria-pressed="${i===0}">${panel.label}</button>`).join("");
  const passages=exhibit.panels.map((panel,i)=>{
    const {file,start,end,sha,code,language}=snippets[panel.id];
    const view=language==="prose"?`<blockquote>${inline(code)}</blockquote>`:codePanel(code,language);
    return `<div class="passage" ${i?"hidden":""}>
      <div class="excerpt-meta"><span title="${escapeText(file)}">${escapeText(file)} · ${start}${start===end?"":"–"+end}</span><small>${sha}</small></div>
      ${view}<p>${inline(panel.note)}</p></div>`;
  }).join("");
  const heading=exhibit.when==="later"?"Later implementation":exhibit.when==="reference"?"From the guide and tests":exhibit.when==="before"?"From the repository":"What changed";
  return `<section class="exhibit"><header><h2>${inline(exhibit.title)}</h2><small>${heading}</small></header>
    ${exhibit.panels.length>1?`<div class="version-tabs" role="group" aria-label="Compare code">${tabs}</div>`:""}
    ${passages}</section>`;
}

document.addEventListener("click",event=>{
  const tab=event.target.closest("[data-snapshot]");
  if(!tab)return;
  setAuto(false);
  const root=tab.closest(".exhibit");
  const old=tab.getBoundingClientRect().top;
  root.querySelectorAll("[data-snapshot]").forEach(t=>t.setAttribute("aria-pressed",t===tab));
  root.querySelectorAll(".passage").forEach((p,i)=>p.hidden=i!==Number(tab.dataset.snapshot));
  if(!tab.closest("dialog"))window.scrollBy(0,tab.getBoundingClientRect().top-old);
  chime([523,784]);
});

function closing(seconds) {
  return `<section class="closing">
    <h2>${icon("star")} ${elapsed(seconds)} of active time ${icon("star")}</h2>
    <p>I started by asking if a language like this existed. Now I was reading a web crawler written in it.</p>
    <div class="resources">
    <a href="https://withzombies.github.io/finch-lang/" target="_blank" rel="noopener">Read the Finch guide</a>
    <a href="https://github.com/withzombies/finch-lang" target="_blank" rel="noopener">Finch on GitHub</a></div></section>`;
}
function completeThread(step) {
  const entry=entryFor(step);
  const agent=chapters[step.chapter].source;
  const board=comparison(entry.id);
  const wordCount=step.prompt.trim().split(/\s+/).length;
  const note=entry.form&&entry.thread!=="review"?"Selections":wordCount<=6?wordCount+(wordCount===1?" word":" words"):"";
  const human=bubble("ryan",speechName(step),step.prompt,note,"",true);
  const reply=step.digest?shortReply(step,entry,agent):agentThread(entry,agent);
  if (step.record==="decisions") {
    briefView(step,human,reply);
    return;
  }
  const exhibit=examplesByRecord[entry.id], passage=exampleView(entry.id);
  const result=(step.outcome?outcome(step):"")+(exhibit?.when==="after"?passage:"");
  const context=board?"":priorView(step,entry);
  const links=step.finale?closing(entry.replies.at(-1).elapsed):"";
  if (step.screenshot) {
    showIssue(step,human,reply);
    return;
  }
  if (step.record==="web-25") {
    showSketch(step);
    action.querySelector(".dialogue.right:last-child").remove();
    action.insertAdjacentHTML("beforeend",reply);
    return;
  }
  const workers=step.workers ? `<div class="workers">${step.workers.map((w,i)=>`<div>${bee(i)}<span>${w}</span></div>`).join("")}</div>`:"";
  if (board) {
    const chains=[...new Set(options[entry.id].map(set=>set.source))];
    if(entry.id==="review-55")chains.push("review-54");
    const source=recordById(chains[0]);
    const earlier=chains.filter(id=>id!==entry.id).map((id,j)=>`<details class="original-proposal">
        <summary>${agent}’s ${chains.length===1?"full proposal":j===0?"original proposal":"follow-up"}</summary>
        <div class="message">${markdown(recordById(id).replies.at(-1).text)}</div></details>`).join("");
    const context=step.asked && step.asked!==source.id ? priorView(step,entry):"";
    const opening=entry.id==="parmap"?`<p class="reminder"><b>Ryan</b> I know we figured out some backpressure stuff already.</p>`:"";
    action.innerHTML = `<div class="decision"><div class="decision-origin">${opening}${board}${context}${earlier}</div>
       <div class="decision-talk">${human}${reply}</div></div>${result}${exhibit?.when!=="after"?passage:""}${links}`;
    return;
  }
  const plan=entry.artifact?`<section class="source-paper"><h2>Gemini’s implementation plan</h2>
    <div class="message">${markdown(entry.artifact.split("## Proposed Changes")[0])}</div>
    <details><summary>All components and verification gates</summary>
    <div class="message">${markdown("## Proposed Changes"+entry.artifact.split("## Proposed Changes")[1])}</div></details></section>`:"";
  const spoken=human+workers;
  action.innerHTML=context+(exhibit?.when==="before"?passage:"")+spoken+result+reply+plan+
    (exhibit?.when==="later"||exhibit?.when==="reference"?passage:"")+links;
}

function threadAnchors() {
  const slots=[[".prior-agent","Earlier"],[".dialogue.left,.brief-paper","Prompt"],[".option-board","Options"],[".exhibit","Code"],[".result","Outcome"],[".agent-reply","Reply"]];
  if(action.querySelector(".experiment"))slots.push([".experiment",action.querySelector(".experiment").dataset.demo]);
  if(action.querySelector(".report-jump"))slots.push([".report-jump","Report"]);
  const items=slots.filter(([selector])=>action.querySelector(selector)).sort(([a],[b])=>
    action.querySelector(a).compareDocumentPosition(action.querySelector(b))&Node.DOCUMENT_POSITION_FOLLOWING?-1:1);
  if (items.length<2) return;
  const nav=document.createElement("nav");
  nav.className="read-jumps";
  nav.setAttribute("aria-label","In this exchange");
  nav.innerHTML=items.map(([s,name])=>`<button data-scroll="${s}">${name}</button>`).join("");
  nav.onclick=event=>{
    const target=event.target.closest("[data-scroll]");
    if(!target)return;
    setAuto(false);
    const element=action.querySelectorAll(target.dataset.scroll);
    const visible=Array.from(element).find(el=>el.offsetHeight);
    visible?.scrollIntoView({block:"start",behavior:animated?"smooth":"instant"});
  };
  action.prepend(nav);
}

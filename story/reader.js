"use strict";

const byId = id => document.getElementById(id);
const { chapters, story, records, preamble, example, workers, replay, designs, screenshots, options, briefStars, snippets, examplesByRecord, setups, pauses, verification, projects } = JSON.parse(byId("source").textContent);
const recordById = id => records.find(r => r.id === id);
const icon = (name, extra = "") => `<svg class="icon ${extra}" aria-hidden="true"><use href="#i-${name}"/></svg>`;
const pad = n => String(n).padStart(2, "0");
const entryFor = step => records.find(record => record.id === step.record);

function activeTime(seconds) {
  return seconds-pauses.reduce((sum,[from,to])=>sum+Math.max(0,Math.min(seconds,to)-from),0);
}
function elapsed(seconds) {
  if (seconds == null) return "Prologue";
  const min = Math.round(activeTime(seconds) / 60);
  return min === 0 ? "0h" : `${Math.floor(min / 60)}h ${pad(min % 60)}m`;
}

// Transcript content is text. Only a small set of formatting delimiters is
// recognized. Historical links stay as labels, never executable markup.
function escapeText(text) {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;").replaceAll("'", "&#39;");
}

const keywords=new Set("as async await break case catch class continue default defer do else enum extension false for func guard if impl import in init let match mutating nil par protocol pub repeat return self sending static struct switch throw throws trait true try type typealias var weak where while associatedtype some any actor newtype fn mod use extern unsafe mut const void int typedef return sizeof static".split(" "));
function highlightCode(source) {
  const scanner=/(\/\/[^\n]*|\/\*[^]*?\*\/|"(?:\\.|[^"\\\n])*"|[@#][\w]+|\b[0-9]+(?:\.[0-9]+)?\b|\b[a-zA-Z_]\w*\b|->|=>|\?\.?)/g;
  return source.split(scanner).map((piece,i,parts)=>{
    if (!(i%2)) return escapeText(piece);
    const kind=piece.startsWith("/")?"comment":piece.startsWith('"')?"str":/^\d/.test(piece)?"num":
      keywords.has(piece)||/^[@#]/.test(piece)?"kw":/^[A-Z]/.test(piece)?"type":
      /^\s*\(/.test(parts[i+1])?"call":/^(->|=>|\?)/.test(piece)?"op":"";
    return kind?`<span class="tok-${kind}">${escapeText(piece)}</span>`:escapeText(piece);
  }).join("");
}
function codePanel(code,language="finch",pasted=false) {
  const lang=language.trim().toLowerCase().replace(/[^a-z0-9_-]/g,"");
  const listing=pasted && lang==="finch";
  const html=listing ? code.split("\n").map(line=>{
    const indent=Math.min((line.match(/^ */)[0].length)+3,14);
    const tokens=highlightCode(line).replace(/&lt;|\(|,|[.](?=<span class="tok-)/g,"$&<wbr>");
    return `<span class="source-row" style="--hanging:${indent}ch">${tokens}</span>`;
  }).join("\n"):lang==="text"||lang==="sh"?escapeText(code):highlightCode(code);
  const pre=`<pre tabindex="0" data-language="${lang||"code"}"><code>${html}</code></pre>`;
  return listing ? `<figure class="pasted-code"><figcaption><b>Finch</b>
    <button data-wrap aria-pressed="true">Wrap lines</button><button data-copy>Copy</button>
    </figcaption>${pre}</figure>`:pre;
}
document.addEventListener("click",async event=>{
  const wrap=event.target.closest(".pasted-code [data-wrap]");
  const copy=event.target.closest(".pasted-code [data-copy]");
  if(!wrap&&!copy)return;
  setAuto(false);
  const parent=(copy||wrap).closest(".pasted-code");
  if (wrap) {
    const off=parent.classList.toggle("unwrapped");
    wrap.setAttribute("aria-pressed",String(!off));
    return;
  }
  const code=parent.querySelector("code");
  try {
    await navigator.clipboard.writeText(code.textContent);
    copy.textContent="Copied";
  }catch{
    const selection=window.getSelection(),range=document.createRange();
    selection.removeAllRanges();
    range.selectNodeContents(code);
    selection.addRange(range);
    copy.textContent="Selected";
  }
  setTimeout(()=>copy.textContent="Copy",1800);
});
function inline(text) {
  const fragments=[];
  const encoded=text.replace(/\[([^\]\n]+)\]\([^)]+\)/g, "$1")
    .replace(/`([^`\n]+)`/g,(_,code)=>{
      const pretty=highlightCode(code);
      fragments.push(`<code>${pretty}</code>`);
      return "\x01"+(fragments.length-1)+"\x02";
    });
  return escapeText(encoded)
    .replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>")
    .replace(/(^|[ (])\*(\S[^*\n]*?)\*(?=[ ,.!?)\n]|$)/g, "$1<em>$2</em>")
    .replaceAll("\n", "<br>").replace(/\x01(\d+)\x02/g,(_,n)=>fragments[n]);
}

function markdown(source,pasted=false,level=3) {
  // Gemini wrapped the entire suggested slash command in a code fence.
  // Let the text wrap and preserve code formatting *inside* each instruction.
  source = source.replace(/```text\n(\/swarm [^]*?)\n```/g, "$1")
    .replace(/^(Swarm orchestration rules:|Required deliverables & hard completion gates .+:)$/gm, "### $1")
    .replace(/\*\(Note: ([^]*?)\)\*$/, "($1)");
  const lines = source.trim().split("\n");
  const parts = [];
  const cells = line => line.trim().slice(1,-1).split("|").map(x => x.trim());
  const starts = line => /^\s*(?:```|#{1,6} |[-*] |\d+\. |---$|\||> )/.test(line);
  for (let i=0; i < lines.length; ) {
    const line = lines[i++].trim();
    if (!line) continue;
    if (line.startsWith("```")) {
      const code = [];
      while (i < lines.length && !lines[i].trim().startsWith("```")) code.push(lines[i++]);
      i++;
      parts.push(codePanel(code.join("\n"),line.slice(3),pasted));
    } else if (line.startsWith("|") && /^\s*\|\s*:?-+/.test(lines[i])) {
      const rows = [cells(line)];
      i++;
      while (lines[i]?.trim().startsWith("|")) rows.push(cells(lines[i++]));
      const table = rows.map((row, j) => {
        const tag = j ? "td" : "th";
        return "<tr>"+row.map((c,k)=>!j&&!k&&!c?"<td></td>":`<${tag}>${inline(c)}</${tag}>`).join("")+"</tr>";
      }).join("");
      parts.push(`<div class="table" tabindex="0"><table>${table}</table></div>`);
    } else if (/^#{1,6} /.test(line)) {
      parts.push(`<h4 aria-level="${level}">${inline(line.replace(/^#+ /, ""))}</h4>`);
    } else if (/^[-*] /.test(line)) {
      parts.push(`<p class="item">${inline(line.slice(2).trim())}</p>`);
    } else if (line === "---") {
      parts.push("<hr>");
    } else {
      let paragraph = line;
      while (lines[i]?.trim() && !starts(lines[i])) paragraph += "\n"+lines[i++].trim();
      parts.push(`<p>${inline(paragraph)}</p>`);
    }
  }
  return parts.join("");
}

const archive = byId("archive");
const results = byId("results");
const query = byId("query");
const article = byId("document");
const haystack = records.map(r => [r.prompt, r.artifact, ...(r.form??[]).flatMap(m=>[m.title,...m.options]),
   r.followingQuestion?.title,...(r.followingQuestion?.options??[]),...r.replies.map(m => m.text)].join(" ").toLowerCase());
let selected, matches = [], filter = -1, term = "";
const sourceName = record => ["Gemini web", "Astra", "Gemini swarm"][record.chapter];

// Keep the choices in reading order, ahead of the reply, in all three views.
function comparison(id, link = true) {
  const groups = options[id];
  if (!groups) return "";
  const agent = chapters[recordById(groups[0].source).chapter].source;
  const sets = groups.map(set => {
    const items = set.items.map(item => {
      const badges = (item.recommended ? `<b class="proposed" title="${agent}’s recommendation">${agent}</b>` : "") +
        (item.selected ? '<b class="chosen" title="Ryan’s preference">Ryan</b>' : "");
      return `<li class="${item.selected ? "selected" : ""}">
        ${item.key ? `<span class="option-key">${item.key}</span>` : ""}
        <div class="option-name">${inline(item.label)}${item.help ? `<small>${inline(item.help)}</small>` : ""}</div>
        ${badges ? `<div class="pick">${badges}</div>` : ""}</li>`;
    }).join("");
    return `<section class="option-set"><h3>${inline(set.title)}</h3><ul>${items}</ul>${set.detail?`<p>${inline(set.detail)}</p>`:""}</section>`;
  }).join("");
  const from=id==="review-55"?"review-54":groups.at(-1).source;
  const button = link && from!==id ? `<button class="expand" data-proposal="${from}">Full proposal</button>` : "";
  const draft=setups[id];
  const example=draft?`<div class="proposal-example">
    <p>${inline(draft.question)}</p>
    ${id==="review-55"?`<div class="wait-examples">${draft.samples.map((code,i)=>
      `<figure><figcaption>${i?"Revised · wait at first read":"First idea · wait at creation"}</figcaption><pre tabindex="0" data-language="finch"><code>${code.split("\n").map(line=>
        line.endsWith("// Wait here")?`<mark>${highlightCode(line.split("//")[0].trimEnd())}</mark>`:highlightCode(line)).join("\n")}</code></pre></figure>`).join("")}</div>`:
      draft.samples.map(code=>codePanel(code)).join("")}</div>`:"";
  return `<div class="option-board" aria-label="${agent}’s options">
      <div class="option-head">${icon("star")} <span role="heading" aria-level="2">${agent}’s options</span> ${button}</div>${example}${sets}</div>`;
}

document.addEventListener("click",event => {
  const target = event.target.closest("[data-proposal]");
  if (!target) return;
  setAuto(false);
  openReader({record:target.dataset.proposal});
});

function openReader(step) {
  query.value = "";
  filter = -1;
  const record = step ? entryFor(step) : records[0];
  archive.dataset.view = step ? "page" : "list";
  if (!archive.open) archive.showModal();
  search(record);
  if (step?.update) {
    const section = article.querySelectorAll(".message")[step.update + 1];
    if (section) article.scrollTop = section.offsetTop - 8;
  }
}

function search(wanted) {
  term = query.value.toLowerCase().trim();
  matches = records.filter((entry,i) =>
    (filter === -1 || entry.chapter === filter) && haystack[i].includes(term));
  byId("filter").innerHTML = ["All", "Gemini", "Astra", "Swarm"].map((name, i) =>
    `<button data-filter="${i-1}" aria-pressed="${filter===i-1}">${name}</button>`).join("");
  byId("count").textContent = `${matches.length} exchange${matches.length === 1 ? "" : "s"}`;
  results.innerHTML = matches.length ? matches.map((entry, i) =>
    `<button data-entry="${i}"><small>${sourceName(entry)} · ${pad(entry.number)}</small>
      <span>${escapeText(entry.prompt.replaceAll("`", ""))}</span></button>`).join("")
    : '<p class="none">No matching exchanges. Try a shorter phrase or another session.</p>';
  readEntry(matches.includes(wanted) ? wanted : matches[0]);
}

function readEntry(entry) {
  selected = entry;
  const index = matches.indexOf(entry);
  const active = results.children[index];
  results.querySelector("[aria-current]")?.removeAttribute("aria-current");
  active?.setAttribute("aria-current","true");
  if (active) {
    const top = active.offsetTop;
    if (top < results.scrollTop || top + active.offsetHeight > results.scrollTop + results.clientHeight) {
      results.scrollTop = top - results.clientHeight / 3;
    }
  }
  byId("earlier").disabled = index <= 0;
  byId("later").disabled = index === matches.length-1;
  byId("place").textContent = entry ? `${index+1} / ${matches.length}` : "";
  const target = entry && story[current]?.record === entry.id && !story[current]?.interlude && !story[current]?.verification && !story[current]?.morning ? current : entry ? stepFor(entry.id) : -1;
  byId("jump").hidden = target < 0;
  byId("jump").dataset.step = target;
  byId("source-label").textContent = entry ? `${sourceName(entry)} · ${pad(entry.number)}` : "";
  article.scrollTop = 0;
  if (!entry) {
    article.innerHTML = '<p class="none">No exchange selected.</p>';
    return;
  }
  const note = [
    "The Gemini web export contains 66 exchanges. It does not identify suggested prompts. The download omits the date in the original title. Early proposals may differ from Finch today.",
    "The Astra conversations follow the book, the README and a second design review. Local paths and the private share link are omitted.",
    "Gemini in Antigravity. Times are elapsed from the first Astra prompt. Machine-specific paths are omitted."
  ][entry.chapter];

  function message(name, text, seconds, human = false) {
    const stamp = seconds == null ? "" : `<time>${elapsed(seconds)} elapsed</time>`;
    return `<section class="message ${human ? "human" : ""}"><h3>${name} ${stamp}</h3>${markdown(text,human,4)}</section>`;
  }
  const scene = story.find(s => s.record === entry.id && s.context);
  const lead = options[entry.id] ? comparison(entry.id) : scene ? `<div class="before-reply">
    <h3>What ${chapters[entry.chapter].source} said before</h3>
    <p>${inline(scene.context.replaceAll("\n\n","\n"))}</p>
    <button id="before" class="quiet">Read that exchange</button></div>` : "";
  article.innerHTML = `<p class="reader-note">${note}</p>` + lead + message(entry.chapter===0 ? "Question" : "Ryan",entry.formatted??entry.prompt,entry.elapsed,true)
    + (screenshots[entry.id] ? editorView(entry.id) : "")
    + (entry.artifact ? message("Gemini · Approved plan",entry.artifact) : "")
    + entry.replies.map(r => message(chapters[entry.chapter].source, r.text, r.elapsed)).join("");
  if (scene && byId("before")) byId("before").onclick = () => {
    filter = -1;
    query.value = "";
    search(records.find(r => r.id === scene.asked));
    article.focus({preventScroll:true});
  };
  if (term) {
    const walker = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) {
      if (walker.currentNode.parentElement.closest(".message") && !walker.currentNode.parentElement.closest("h3")) {
        nodes.push(walker.currentNode);
      }
    }
    for (const node of nodes) {
      const val = node.data;
      const lower = val.toLowerCase();
      let from = 0, pos;
      const fragment = document.createDocumentFragment();
      while ((pos = lower.indexOf(term,from)) >= 0) {
        const mark = document.createElement("mark");
        mark.textContent = val.slice(pos,pos+term.length);
        fragment.append(val.slice(from,pos),mark);
        from = pos+term.length;
      }
      if (from) { fragment.append(val.slice(from)); node.replaceWith(fragment); }
    }
    const first = article.querySelector("mark");
    if (first) article.scrollTop = first.offsetTop - article.clientHeight / 4;
  }
}

function turnPage(delta) {
  const next = matches[matches.indexOf(selected)+delta];
  if (next) readEntry(next);
}

byId("show-results").onclick = () => {
  archive.dataset.view = "list";
  results.querySelector("[aria-current]")?.focus();
};
results.onclick = e => {
  const button = e.target.closest("button[data-entry]");
  if (!button) return;
  archive.dataset.view = "page";
  readEntry(matches[+button.dataset.entry]);
  if (!byId("show-results").offsetWidth) return;
  article.focus();
};
query.oninput = () => search();
query.onkeydown = e => {
  if (selected && e.key === "Enter" && !e.isComposing) {
    e.preventDefault();
    archive.dataset.view = "page";
    article.focus();
  }
};
byId("filter").onclick = e => {
  const button = e.target.closest("[data-filter]");
  if (!button) return;
  filter = +button.dataset.filter;
  search();
  byId("filter").querySelector('[aria-pressed="true"]').focus({preventScroll:true});
};
byId("earlier").onclick = () => turnPage(-1);
byId("later").onclick = () => turnPage(1);
byId("download").onclick = () => {
  const raw = preamble + records.filter(r => r.chapter === 0).map(r =>
    `===== Exchange ${pad(r.number)} =====\n\nQuestion\n\n${r.prompt}\n\nGemini\n\n${r.replies[0].text}`).join("");
  const link = document.createElement("a");
  link.download = "gemini.txt";
  link.href = URL.createObjectURL(new Blob([raw], {type:"text/plain;charset=utf-8"}));
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href),30000);
};

// Reconstructed from the two pasted editor views. The lines come from the
// Finch examples, with the exact diagnostic messages transcribed in build.mjs.
const diagnostic = byId("diagnostic");

function highlightLine(source) {
  return source.split(/(\/\/\/.*|".*?")/).map((s,i) => {
    if (i%2) return `<span class="${s.startsWith('"')?"literal":"comment"}">${escapeText(s)}</span>`;
    return escapeText(s)
      .replace(/\b(func|var|let|import|if|while|class|struct|return|else|in)\b/g,'<b>$1</b>')
      .replace(/\b(String|Bool|Int|Debug|Equatable)\b/g,"<em>$1</em>")
      .replace(/\b(\d+)\b/g,'<i>$1</i>')
      .replace(/\b(stringLess|sortedStrings|main|weightedSum|new|push|total|toArray|sorted)\b/g,'<span class="method">$1</span>');
  }).join("");
}
function viewCode(id, expanded) {
  const rows = screenshots[id].source.split("\n");
  const imports = id === "bridge";
  const first = expanded ? 0 : imports ? 3 : 20;
  const lines = expanded ? rows : rows.slice(first, imports ? 8 : 23);
  return lines.map((line,index) => {
    const key = imports ? line.includes("let weighted") : line.includes("func sortedStrings");
    let code = highlightLine(line);
    if (imports && /^(import |    print\(weighted)/.test(line)) code = `<u>${code}</u>`;
    else if (imports) code = code.replace(/stats\./,"<u>stats</u>.");
    else if (line && first+index >= 4 && first+index <= 22) {
      code = `<u>${code}</u>`;
    }
    return `<span class="line${key?" selected":""}">${code||" "}</span>`;
  }).join("");
}
function editorView(id,expanded=false,fixed=false) {
  const shot = screenshots[id];
  const inspect = `<button data-inspect="${id}" aria-label="Expand recreated screenshot" title="Expand screenshot">${icon("full")}</button>`;
  return `<figure class="ide ${id} ${expanded?"expanded":"repro"}" data-fixed="${fixed}" data-file="${id}">
    <figcaption>${icon("file")}<strong>${shot.file}</strong>${expanded?"":inspect}</figcaption>
    <div class="code-view" tabindex="0" aria-label="Recreated editor view of ${shot.file}">
      <pre><code>${viewCode(id,expanded)}</code></pre>
      <div class="ide-message" aria-live="polite">
        <span class="problem">${escapeText(shot.error)}${!expanded||id==="bridge"?"":'<span class="signature">func sortedStrings(_ items: [String]) -&gt; [String]<br><b>onExit</b>-safe</span>'}</span>
        <span class="clear">${expanded?inline(shot.fix):"No diagnostics. Same Finch code."}</span>
      </div>
    </div>
    <div class="compare" role="group" aria-label="Compare diagnostics">
      <button data-fixed="false" aria-pressed="${!fixed}">As reported</button>
      <button data-fixed="true" aria-pressed="${fixed}">After the fix</button>
    </div>
  </figure>`;
}
function showIssue(step, prompt, answer) {
  action.innerHTML = `<div class="issue-view">${prompt}${editorView(step.record)}${answer}</div>${outcome(step)}`;
}
function inspectFile(id,fixed) {
  setAuto(false);
  byId("full-file").innerHTML = editorView(id,true,fixed);
  diagnostic.showModal();
}
document.addEventListener("click", event => {
  const button = event.target.closest(".ide button");
  if (!button) return;
  setAuto(false);
  const figure = button.closest(".ide");
  if (button.dataset.inspect) inspectFile(button.dataset.inspect,figure.dataset.fixed==="true");
  else {
    figure.dataset.fixed = button.dataset.fixed;
    for (const control of figure.querySelectorAll(".compare button")) {
      control.setAttribute("aria-pressed",control.dataset.fixed===figure.dataset.fixed);
    }
    chime(button.dataset.fixed==="true"?[523,659,784]:[392,330]);
  }
});

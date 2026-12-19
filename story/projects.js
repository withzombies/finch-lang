// The first README and the original editor files all used the same example.
function branding(node) {
  node.innerHTML=`<header><h2>${icon("book")} Designing Finch</h2>
    <div role="group" class="mini-tabs" aria-label="Original Finch artwork">
      <button data-cover="book" aria-pressed="true">Book</button><button data-cover="readme" aria-pressed="false">README</button>
    </div></header>
    <figure class="original-art" data-cover="book"><div role="img" aria-label="Original Designing Finch cover"></div>
      <figcaption>Book cover · 7b6e055</figcaption></figure>`;
  node.onclick=event=>{
    const pick=event.target.closest("button[data-cover]");
    if(!pick)return;
    setAuto(false);
    const name=pick.dataset.cover;
    node.querySelectorAll("button[data-cover]").forEach(b=>b.setAttribute("aria-pressed",b===pick));
    const figure=node.querySelector("figure");
    figure.dataset.cover=name;
    figure.querySelector("div").setAttribute("aria-label",name==="book"?"Original Designing Finch cover":"Original Finch README banner");
    figure.querySelector("figcaption").textContent=(name==="book"?"Book cover":"README banner")+" · 7b6e055";
  };
}
function twoWords(node) {
  node.innerHTML=`<header><h2>${icon("file")} Two words in the README</h2>
    <div role="group" class="mini-tabs" aria-label="Choose a README example">
      <button data-mode="0">Sequential</button><button data-mode="1">Parallel</button>
    </div></header><div class="quote-pair">
    <pre tabindex="0" data-language="finch"><code></code></pre>
    <div><div class="line-pair"><b>Flight</b><b>Hotel</b></div><p aria-live="polite"></p></div>
    </div>`;
  function set(i) {
    node.querySelectorAll("[data-mode]").forEach(b=>b.setAttribute("aria-pressed",+b.dataset.mode===i));
    node.querySelector("code").innerHTML=highlightCode(projects.samples[i]).replaceAll('class="tok-kw">par<','class="tok-kw emphasis">par<');
    node.querySelector(".line-pair").classList.toggle("joined",!!i);
    node.querySelector("p").textContent=i?
      "Two independent requests can overlap. The addition waits for both prices.":
      "The hotel lookup waits until the flight price comes back.";
  }
  node.onclick=e=>{
    const btn=e.target.closest("button");
    if(btn){setAuto(false);set(+btn.dataset.mode);chime([392,523])}
  };
  set(1);
}

function editorTokens(node,kind) {
  const vim=kind==="vim";
  node.innerHTML=`<header><h2>${icon("terminal")} ${vim?"Vim":"JetBrains"} · travel_quote.finch</h2>
    <small>${vim?"b0bb069 · Vim syntax":"53a39ab · TextMate"}</small></header>
    <div class="token-demo"><pre data-language="finch" tabindex="0"><code></code></pre>
    <div class="inspect">
      <h3>Inspect a token</h3>
      <div class="mini-tabs" role="group" aria-label="Highlight a token in the file">
        ${projects.tokens.map((data,i)=>`<button data-token="${i}">${highlightCode(data.token)}</button>`).join("")}
      </div>
      <div class="scope-name" aria-live="polite"></div>
    </div></div>`;
  function choose(index){
    const active=projects.tokens[index];
    const html=highlightCode(projects.samples[1]).replaceAll(">"+active.token+"<",`><mark>${active.token}</mark><`);
    node.querySelector("pre code").innerHTML=html;
    node.querySelectorAll("[data-token]").forEach(b=>b.setAttribute("aria-pressed",+b.dataset.token===index));
    node.querySelector(".scope-name").innerHTML=`<small>${vim?"Vim syntax group":"TextMate scope"}</small><code>${active[vim?"vim":"textmate"]}</code>`;
  }
  node.onclick=e=>{
    const btn=e.target.closest("[data-token]");
    if(btn){setAuto(false);choose(+btn.dataset.token);chime([392,523])}
  };
  choose(3);
}
function iconPreview(node) {
  node.innerHTML=`<header><h2>${icon("folder")} The Finch file icon</h2>
    <small>JetBrains · d5bb6de</small></header>
    <div class="icon-row">
      ${["Light","Dark"].map(style=>`<div class="editor-theme ${style.toLowerCase()}">
        <div class="mark-sample" aria-hidden="true"></div>
        <div><b>${style} theme</b><p><i></i>hello_42.finch</p><p><i></i>travel_quote.finch</p></div>
      </div>`).join("")}
    </div>`;
}

const moduleDescriptions={
  encoding:["Bytes and formats","Base64, Base32, hex and URL encodings share a byte-oriented interface."],
  bytes:["Bytes and formats","Pack and unpack binary fields, with a reader and writer for byte sequences."],
  mem:["Bytes and formats","Keep a ring buffer, pool temporary byte arrays or hold secret bytes with redacted debug output."],
  toml:["Bytes and formats","Use the same encoding and decoding traits for a configuration file and a JSON response."],
  asn1:["Bytes and formats","Read and write tagged binary values and object identifiers."],
  iter:["Everyday tools","Group, window and combine sequences using adapters that can feed the next operation."],
  bignum:["Everyday tools","Represent numbers too large for a machine word and decimal values without binary rounding."],
  datetime:["Everyday tools","Make an instant, a calendar date and a time in a particular zone into different types."],
  log:["Everyday tools","A sink decides where a structured event goes. A formatter decides what it looks like."],
  trace:["Everyday tools","Follow a request across operations by attaching spans and choosing an exporter."],
  regex:["Everyday tools","Wrap the Rust regular-expression engine in a Finch interface."],
  fs:["Files and security","Swap the OS filesystem for an in-memory implementation through a trait."],
  watch:["Files and security","Receive file changes through a watcher, with a substitute for tests."],
  tempfile:["Files and security","Create a temporary file and tie its cleanup to its lifetime."],
  compress:["Files and security","Support gzip, zlib and deflate. Bound how large an expanded result can become."],
  hash:["Files and security","Hash a payload or compute a message authentication code behind a native boundary."],
  crypto:["Files and security","Give Finch callers a typed interface to existing Rust cryptography libraries."],
  http:["Network and storage","Keep requests readable. A transport can carry them over the network or answer them in a test."],
  redis:["Network and storage","Speak the Redis wire protocol and offer a key-value interface with an in-memory alternative."],
  sqlite:["Network and storage","Connect to a local SQLite database using an embedded native library."],
  postgres:["Network and storage","The first plan proposed a PostgreSQL wire client. Ryan soon asked for a common SQL interface."]
};
function batteries(node) {
  const groups=[...new Set(Object.values(moduleDescriptions).map(row=>row[0]))];
  const buttons=groups.map((group,i)=>`<div><h3>${bee(i)}${group}</h3>
    <div>${projects.slots.filter(k=>moduleDescriptions[k][0]===group).map(key=>`<button data-module="${key}">${key}</button>`).join("")}</div>
  </div>`).join("");
  node.innerHTML=`<header><h2>${icon("chip")} 21 new module names</h2><small>First wave · 25d1e97</small></header>
    <div class="module-board" role="group" aria-label="Explore the proposed standard library">${buttons}</div>
    <div class="module-body"><div aria-live="polite"></div>
      <button data-step="${stepFor("library")}">${icon("replay")}Ryan’s list</button>
    </div>`;
  function select(key) {
    node.querySelectorAll("[data-module]").forEach(b=>b.setAttribute("aria-pressed",b.dataset.module===key));
    node.querySelector(".module-body div").innerHTML=`<h3>${key} <small>Original plan</small></h3><p>${moduleDescriptions[key][1]}</p>`;
  }
  node.onclick=event=>{
    const btn=event.target.closest("[data-module]");
    if(!btn)return;
    setAuto(false);select(btn.dataset.module);chime([523,784]);
  };
  select("http");
}

Object.assign(demos,{
  "assets-1":["Artwork",branding],
  "assets-5":["Example",twoWords],
  vim:["Vim syntax",node=>editorTokens(node,"vim")],
  jetbrains:["TextMate",node=>editorTokens(node,"jetbrains")],
  icons:["Icons",iconPreview],
  batteries:["21 modules",batteries]
});

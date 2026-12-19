// Presentation edits only. Source records stay untouched in the reader.
const corrections = [
  ["intial","initial"], ["undercontrol","under control"], ["explictly","explicitly"],
  ["infalliable","infallible"], ["potentionally","potentially"], ["reutrns","returns"],
  ["manipultion","manipulation"], ["interator","iterator"], ["iteracting","interacting"],
  ["fallability","fallibility"], ["curios","curious"], ["lookong","looking"], ["aquire","acquire"],
  ["a redit client","a Redis client"], ["jetbrains","JetBrains"], ["idea also","IDEA also"],
  ["postgres","Postgres"], ["sqlite","SQLite"], ["mysql","MySQL"], ["http ","HTTP "],
  ["asn1","ASN.1"], ["toml","TOML"], ["python","Python"], ["api","API"], ["tls","TLS"],
  ["imediate", "immediate"], ["colide","collide"], ["toa void","to avoid"], ["yess","yes"],
  ["sythensize","synthesize"], ["paterns","patterns"], ["rathern","rather"], ["wholy","wholly"],
  ["faning","fanning"], ["practies","practices"], ["genericly","generally"],
  ["convienince","convenience"], ["conposable","composable"], ["rhey","they"],
  ["quota ir share","quota or share"], ["like were missing","like we’re missing"],
  ["and its only","and it’s only"], ["its assumed","it’s assumed"],
  ["concurrency..maybe","concurrency… maybe"], ["shoudl","should"], ["woudl","would"],
  ["rustrover","RustRover"], ["vscode","VS Code"], ["lsp","LSP"], ["cpu","CPU"],
  ["swift","Swift"],["rust","Rust"],["gemini","Gemini"],["kotlin","Kotlin"],["java","Java"],
  ["linux","Linux"],["docker","Docker"],["colima","Colima"],["cranelift","Cranelift"],
  ["vm","VM"],["lets","let’s"],["i","I"],["miri","Miri"],["kani","Kani"],
  ["greenthreads","green threads"],["greenthread","green thread"],["parmap","parMap"]
];
const substitutions = corrections.map(([from,to]) => [new RegExp("(^|[ (])"+from+"(?=\\b)","gm"),"$1"+to]);
const editorial = {
  "vim":[["for vim","for Vim"]],
  "jetbrains":[["rustrover/idea","RustRover/IDEA"]],
  "icons":[["nice for the","Nice! For the"],["bundle can","bundle, can"],["finch logo","Finch logo"],["to the icons","to the icons?"]],
  "readme-1":[["readme","README"],["finch","Finch"]],
  "readme-2":[["readme","the README"],["confuing","confusing"],["arc,","ARC,"]],
  "assets-1":[["readme","README"],["Lets","Let’s"]],
  "assets-2":[["readme","README"],["github","GitHub"]],
  "assets-4":[["no gc","no GC"],["readme","README"]],
  "assets-5":[["erlang","Erlang"],["from go","from Go"],["like adding func","like adding `func`"]],
  "review-1":[["Are any poor decisions?","Are there any poor decisions?"]],
  "review-2":[["how go solve","how Go solves"]],
  "review-4":[["parMap","`parMap`"]],
  "review-6":[["? do","? Do"]],
  "review-7":[["sending","`sending`"]],
  "review-9":[["useable","usable"]],
  "review-12":[["Whats","What’s"]],
  "review-14":[["atomic rcs","atomic RCs"]],
  "review-16":[["How could it work whywont it work what is good what is bad how do others handle it","How could it work? Why won’t it work? What is good? What is bad? How do others handle it?"]],
  "review-23":[["thoguht","thought"]],
  "review-42":[["erlang","Erlang"]],
  "review-48":[["thoguht","thought"],["rehashinga","rehashing a"]],
  "review-52":[["Optoin","Option"]],
  "review-55":[["option c","Option C"]],
  "web-1":[["combination of swift","combination of Swift"]],
  "web-2":[["has await","has `await`"]],
  "web-7":[["we able able","we be able"]],
  "web-57":[["forStringandArray","for `String` and `Array`"]],
  "web-25":[["the par keyword","the `par` keyword"]],
  "web-61":[["call it finch","call it Finch"]],
  "web-65":[["into finch","into Finch"]],
  "start":[["like go just","like Go just"]],
  "decisions":[["go's go routines","Go’s goroutines"],["finch imports","Finch imports"],
    ["let and var","`let` and `var`"],["doTheThing(withCollection: arr)","`doTheThing(withCollection: arr)`"],
    ["with _.","with `_`."],["the ?","the `?`"],["guard else","`guard else`"],["withScope","`withScope`"],
    ["like defer","like `defer`"],["arm64 mac","arm64 Mac"],["arm64 linux","arm64 Linux"],
    ["x64 linux","x64 Linux"],["CFFI","C FFI"],["M:N asap","M:N ASAP"]],
  "throw":[["yes lets","Yes, let’s"],["try and catch","`try` and `catch`"]],
  "result":[["(fetchUser()?).name","`(fetchUser()?).name`"],["guard let else or if let or case let","`guard let else` or `if let` or `case let`"]],
  "cancel":[["imediate cancellation yes","Immediate cancellation, yes"]],
  "a-13":[["error on the side","err on the side"],["utf8","UTF-8"],["var vs let","`var` vs `let`"],["Extensions yes impl","Extensions, yes, `impl`"]],
  "a-56":[["type Item","`type Item`"]],
  "a-58":[["free floating type Item","free-floating `type Item`"]],
  "a-61":[["inherit to","inherent to"]],
  "a-65":[["yes lets","Yes, let’s"]],
  "a-94":[["Onward. ",""]],
  "a-99":[["yes, onward!","Yes!"]],
  "a-100":[["that pub init syntax","that `pub init` syntax"],["ALso .copy","Also `.copy`"]],
  "a-106":[["yes definitely C","Yes, definitely C"]],
  "a-119":[["Yeah, onto the next decision","Yeah."]],
  "a-121":[[".add(1)","`.add(1)`"]],
  "a-127":[["onward, ",""]],
  "parmap":[["what it should","What? It should"]],
  "plan":[["the finch standard","the Finch standard"]],
  "worklist-call":[["yes bur","Yes, but"]],
  "library":[["native finch!","native Finch!"],["http (","HTTP ("],["the jiff one","the Jiff one"],
    ["h1.1/h2/h3","H1.1/H2/H3"],["the love of god","the love of God"]],
  "archiver":[["in go?","in Go?"]],
  "par-style":[["im surprised","I’m surprised"],["isnt","isn’t"],["par let","`par let`"]],
  "queue":[["on par let","on `par let`"]],
  "walkthrough":[["a url cracking/parsing library","a URL cracking/parsing library"],
    ["a generic uri/url","a generic URI/URL"],["early returns guard else","early returns, `guard else`"],
    ["map or forEach","`map` or `forEach`"],["What is res?","What is `res`?"],
    ["The cli","The CLI"],["clap like","clap-like"],["hand writing json","handwriting JSON"],
    ["an ascii coloring","an ASCII coloring"],["future tui","future TUI"]],
  "pool":[["the intel","The Intel"]],
  "audit":[["batteries included","batteries-included"],["Search the web. How","Search the web.\n\nHow"],
    ["in finch following finch's","in Finch following Finch’s"],["that's Sync","that’s `Sync`"]],
  "yes":[["yes go","Yes, go"]]
};
export function formattedCode(id, source) {
  const fence = s => "```finch\n"+s.trimEnd()+"\n```";
  if (id==="a-43" || id==="http-generic" || id==="http-guide") {
    return source.replace(/^(?:import http\n\n)?func [^]*^\}/m, fence);
  }
  if (id!=="walkthrough") return source;
  // The manifest is a complete function. Other pastes start mid-closure.
  // Select each listing once, before editing any prose.
  const lines=source.trim().split("\n");
  const blocks=[[4,9],[12,16],[20,26],[29,33],[36,48],[51,52],[55,66],[73,97],[104,107]];
  if(lines.length!==111||!lines[72].startsWith("/// Encodes"))throw Error("Crawler prompt changed");
  for(const [first,last] of blocks.reverse()) {
    const part=lines.slice(first-1,last);
    const indent=Math.min(...part.filter(l=>l.trim()).map(l=>l.search(/\S/)));
    const body=part.map((l,i)=> (first===29&&i>0?"    ":"")+(i?l.slice(indent):l.trimStart())).join("\n");
    if(body.replace(/\s/g,"")!==part.join("").replace(/\s/g,""))throw Error("Changed pasted code");
    lines.splice(first-1,part.length,"",fence(body),"");
  }
  return lines.join("\n").replace(/\n{3,}/g,"\n\n")
    .replace("impl < DB: sql.SqlExecutor > ManifestStore<DB>","`impl < DB: sql.SqlExecutor > ManifestStore<DB>`");
}
export function copyPrompt(entry) {
  let text = entry.prompt.trim();
  if (entry.form && entry.thread!=="review") return entry.form.map(({answer},i)=>`${i+1}. ${answer.replace(/^\(Recommended\) /,"")}`).join("\n\n");
  if (entry.id === "launch") return text.replace(/\n +/g,"\n").replace(/\n(?!(?:\n|Swarm |Required |\d+\. |- ))(?<=\S\n)/g," ");
  text=entry.formatted??formattedCode(entry.id,text);
  for (const [from,to] of editorial[entry.id] ?? []) text=text.replaceAll(from,to);
  text = text.replaceAll("Result<Report, DbError>", "`Result<Report, DbError>`");
  text = text.split(/(```[^]*?```|`[^`\n]+`)/).map((part,i) => {
    if (i%2) return part;
    for (const [pattern,replacement] of substitutions) part=part.replace(pattern,replacement);
    return part.replace(/(^|[.!?] +|\n)([a-z])/g, (_,start,c) => start+c.toUpperCase());
  }).join("");
  if (entry.id==="decisions") text = text.split("\n").map((line,i)=>i>=2 && line ? "- "+line : line).join("\n");
  if (entry.id==="a-13") text = text.split("\n").map(line=>line?"- "+line:"").join("\n");
  if (entry.id==="library") {
    text=text.replace("!). HTTP (","!).\n\n- HTTP (").replace(/, (encoders\/decoders|a cryptography|some data manipulation|logging,|date and time|gzip and|more iterator tools|hashing,|file watching|regex \()/g,"\n- $1")
      .replace("client. Ideally","client.\n\nIdeally");
  }
  return text;
}

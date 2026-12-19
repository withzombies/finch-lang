// A reply like “I like D” needs the complete set that preceded it. Collect
// the headings directly from Astra's answer, including the sets continued
// across multiple exchanges. Short explanations are editorial, not quotes.
import assert from "node:assert/strict";

const id = value => typeof value === "number" ? "a-" + value : value;
const key = i => String.fromCharCode(65+i);
export function readOptions(lookup) {
  const options = {};
  const answer = source => lookup.get(id(source)).replies.at(-1).text;
  function add(target,source,title,rows,proposed,chosen,detail="",letters=true) {
    const name = id(target);
    assert.ok(lookup.has(name), name);
    const items = rows.map(([label,help],i) => ({
      label, help, key:letters ? key(i) : "",
      recommended:proposed?.includes(key(i)), selected:chosen?.includes(key(i))
    }));
    (options[name] ??= []).push({source:id(source),title,items,detail});
  }
  function set(target,source,title,expected,proposed,chosen,notes=[],detail="") {
    const labels = answer(source).split("\n").flatMap(line => {
      if(String(source).startsWith("review-")&&!line.startsWith("#"))return [];
      const match = line.match(/^(?:#{2,4} (?:\d+\. )?(?:Option )?|\*\*Option )([A-D])(?:\.| —) (.+)$/);
      if (!match) return [];
      const [,letter,text] = match;
      return [{letter,label:text.split("**")[0].replace(/ \(recommended\)$|\.$/g,"")}];
    });
    assert.equal(labels.map(x=>x.letter).join(""),expected,`Missing options in ${source}`);
    add(target,source,title,labels.map(({label},i)=>[label,notes[i]]),proposed,chosen,detail);
  }

  const spellings = answer("throw").split("\n").filter(l => l.startsWith("| `->"))
    .map(l=>l.split("|").slice(1,-1).map(c=>c.trim()));
  assert.equal(spellings.length,6);
  add("result","throw","How should a fallible function read?",spellings,"C","A",
    "A second choice concerned `?`. Astra proposed `(fetchUser()?).name` for propagation and `user?.name` for optional chaining. Another option used `^` to propagate.",false);

  set(19,18,"Where does an iterator keep its position?","ABC","B","C",[
    "Each step returns the next position.",
    "The caller keeps a position alongside the collection.",
    "A cursor moves itself forward. Aliases share its position."
  ],"The concern with C was paying for a heap allocation on every loop.");
  set(34,33,"What about weak closure captures?","ABCD",null,null,[],
    "Astra favored weak stored properties. These were separate ways to handle observers without a weak capture list.");
  set(38,37,"How should a cancelled operation clean up?","ABCD");
  set(39,38,"Who guarantees cleanup?","ABC","C","C");
  const blocks = [...answer(39).matchAll(/^## ([123])\. (.+)$/gm)];
  assert.equal(blocks.length,3);
  add(40,39,"How should trailing blocks read?",blocks.map(([,n,label])=>[n+". "+label.replace(" ⭐","")]),"A","A","",false);

  // Escaping and parallel use are independent choices in the same reply.
  const capture = [...answer(45).matchAll(/^\*\*Option ([A-C]) — (.+)\*\*$/gm)];
  assert.equal(capture.map(m=>m[1]).join(""),"ABCABC");
  add(46,45,"Can a closure outlive its call?",capture.slice(0,3).map(m=>[m[2]]),"A","C");
  add(46,45,"How do we declare parallel closures?",capture.slice(3).map(m=>[m[2]]),null,"C",
    "Both decisions could use compiler analysis, with no new annotations for callers.");
  const leases = answer(46).split("\n").filter(l=>/^\| [ABC] \|/.test(l)).map(l=>[l.split("|")[2].trim()]);
  assert.equal(leases.length,3);
  add(47,46,"What if a connection escapes?",leases,null,"C");
  set(49,48,"When can the pool reuse a connection?","ABCD",null,"A");
  set(59,58,"How should a trait declare its item type?","ABCD","A","D",[
    "`trait Cursor<Item>`","`trait Cursor(Item)`","`func next() -> Self.Item?`","`associatedtype Item`"
  ]);
  set(61,60,"What belongs at module scope?","ABC","C","AB");
  set(67,66,"How do service errors reach a caller?","ABCD","B","A");
  set(72,71,"How should a mutex update a value?","ABCD","C",null);
  set(75,71,"How should a mutex update a value?","ABCD","C","C");
  set(84,83,"What if a consumer is too slow?","ABC",null,"BC");
  set(93,92,"Who owns a permit after cancellation?","AB","B","B");
  set(95,94,"What if acquiring a resource fails?","AB","A","A");
  set(97,96,"How can the compiler check cleanup?","AB","A","A");
  set(100,99,"How do we expose a generated initializer?","ABC","A","A");
  set(106,105,"When is construction public?","ABC","C","C",[
    "`pub struct Point(pub let x: Int, pub let y: Int)`",
    "`pub memberwise struct Point`",
    "`pub struct Point` with public fields and defaults for any hidden fields."
  ]);
  set(110,109,"How do you customize serialization?","ABC","A","A");
  set(112,111,"How do we ask for generated code?","ABCD",null,"D");
  set(115,114,"The input omits `retries`. What happens?","AB","A","B",[
    "Even a field with a default has to appear in the JSON.",
    "A declaration of `retries: Int = 3` supplies the missing value."
  ],"Both versions reject bad types. Only B allows a default to fill a missing key.");
  set(117,116,"What does an immutable default mean?","AB","B","B");
  set(120,119,"A counter starts at 10. Add 4.","ABC","C","B",[
    "The caller gets `14`.","The caller gets `10`.","The caller gets a pair containing `10` and `14`."
  ]);
  set(126,125,"Does Finch need a select operation?","ABC","A","A");
  set("parmap",127,"Which result reaches the caller first?","AB","A",null,[
    "`A, B, C, D`. Even B waits 500 ms for A.",
    "Keep the ordered default and offer a second operation for `B, D, C, A`."
  ],"A takes 500 ms, B takes 20 ms, C takes 80 ms and D takes 40 ms. Ryan wanted completion order as the default.");
  set(134,133,"What if a shared fetch loses its last waiter?","ABC","A","A");
  set(136,135,"What does a timeout return?","AB","B","B");
  set(140,138,"Which event wins the timeout race?","ABCD",null,"A",[
    "Use the first published outcome.",
    "Reject a result past the deadline.",
    "The operation checks for expiry as it works.",
    "Interrupt execution at the deadline."
  ],"The deadline is 250 ms. The work finishes at 253 ms and the timer runs at 258 ms. After comparing other languages, Astra changed its recommendation to A.");

  add("pool","worklist","Three ways to discover more pages",[
    ["1. Task group","Workers add tasks to the group as they find links."],
    ["2. Intel TBB worklist","A feeder adds more work. Results flow into the next stage."],
    ["3. Stream generator","A producer emits a stream for downstream processing."]
  ],null,"B","",false);
  set(53,52,"Which methods should a wrapper forward?","ABC",null,"A");
  set(56,55,"Who chooses the cursor’s element type?","AB","B","B");
  set(77,76,"What if a call waits while holding a mutex?","ABCD","C",null);
  set(79,78,"How should a transfer lock two accounts?","ABC",null,"A");
  set(85,84,"Does iteration need a new trait?","ABC",null,null);
  set(86,84,"Where does the cursor get a scope?","ABC","A","A",[],
    "Astra refined A in the next exchange. A loop supplies a scope implicitly. A direct call has to pass it.");
  set(90,89,"A shared array belongs to one task again. What now?","ABC","B",null);
  set(91,89,"When can a buffer use cheaper counts?","ABC","C","C",[],
    "After revisiting the Gemini discussion, Astra switched from B to C, with demotion delayed until the next eligible write.");
  add(99,98,"Who can implement final cleanup?",[
    ["Restricted `Drop`","Allow libraries to write hooks under compiler checks."],
    ["Library cleanup token","A closure can capture its own resource."],
    ["Built-in resources only","Simpler to implement, but less useful to library authors."]
  ],"A","A");
  set(105,"init","What could replace a bare `pub init`?","AB","A",null);
  set(108,107,"Which strings compare equal?","AB","A","A");
  set(119,118,"How does a decoder distinguish missing from null?","ABC","B","B");
  set(123,122,"Should `.ok` alone imply `Never`?","AB","A",null);
  set(131,130,"Where should ready results wait?","ABC","A",null);
  const reviewed=n=>"review-"+n;
  function question(to,from,title,keys,prefer,chosen,detail="",notes=[]) {
    set(reviewed(to),reviewed(from),title,keys,prefer,chosen,notes,detail);
  }
  const returning=lookup.get(reviewed(6)).form[0];
  const callback=lookup.get(reviewed(7)).followingQuestion;
  for(const [question,text] of [
    [returning,"The `sending` result in A is the proposal Ryan is about to question."],
    [callback,"Astra also asked about copying a callback. Ryan returned to the socket first."]
  ])add(reviewed(7),reviewed(7),question.title,question.options.map(o=>[o]),null,null,text,false);
  const closureOptions=answer(reviewed(13)).split("\n").filter(l=>/^\| (?:\*\*)?[ABC]\. /.test(l)).map(line=>{
    const [title,pros,cons]=line.split("|").slice(1,4).map(c=>c.trim().replaceAll("**",""));
    return [title.slice(3),pros+" "+cons];
  });
  assert.equal(closureOptions.length,3);
  add(reviewed(14),reviewed(13),"What if two copies both give away the same socket?",closureOptions,"A",null);
  question(17,16,"What can a closure do with its socket?","ABC","A","AC",
    "Astra recommended A and raised C as a separate networking question. Ryan wanted both. The socket would become a shareable handle. The rule for transferring other captures still mattered.");
  question(19,18,"Can a stored closure cross a task boundary?","ABCD","D","D");
  question(21,20,"How strict should cleanup be?","ABCD","B","B");
  question(23,22,"What if a dead cycle still holds a buffer?","ABCD","C",null);
  question(26,25,"Which value should the old subscription’s cleanup see?","ABC","A","A");
  question(28,27,"What can other tasks observe?","ABC","A","A");
  question(30,29,"What if the completion order changes a sum?","ABCD","AB","AB",
    "Astra also suggested C as a library addition. Ryan added one more arithmetic policy in his next prompt.");
  question(33,32,"What can implement Cursor?","ABCD","A","A");
  question(35,34,"When should the traversal close?","ABCD","B","A");
  question(37,36,"What happens when one source fails to open?","ABCD","A","A");
  question(39,38,"Where should the timeout body run?","ABC","A","A");
  question(41,40,"Can I safely retry an order?","ABCD","B","B");
  question(42,41,"How can one fetch be cancelled on its own?","ABCD","D","D",
    "Astra was torn between A and D. Ryan asked how other green-thread runtimes handle cancellation.");
  question(43,41,"Who gets to cancel an operation?","ABCD","D","D");
  const cancellationTypes=[...answer(reviewed(42)).matchAll(/^\*\*Option ([123]) — (.+)\*\*$/gm)];
  assert.equal(cancellationTypes.length,3);
  add(reviewed(43),reviewed(42),"What does cancellation return?",
    cancellationTypes.map(([,n,label])=>[n+". "+label]),"B","B","",false);
  add(reviewed(44),reviewed(43),"Two remaining details",[
    ["Permanent cancellation","Repeating `cancel()` is harmless. A new operation gets a fresh handle."],
    ["Grouped cancellation","One handle can cancel several operations."]
  ],"AB","AB","",false);
  question(46,45,"When should an observer release its callback?","ABC","B","B");
  question(47,46,"What if an old load tries to overwrite fresh data?","ABCD","D","D");
  question(48,47,"Which modules may add methods or initializers?","ABC","A","A");
  question(50,49,"1 of 8 · What should a dictionary do with nil?","ABC","A","A");
  question(51,50,"2 of 8 · What type should a chained access return?","AB","A","A");
  question(52,51,"3 of 8 · How do nested optionals become JSON?","ABC","A","A");
  question(53,52,"4 of 8 · Where does the condition end?","ABC","AC","AC");
  question(54,53,"5 of 8 · When does a closure join its child?","ABC","A",null);
  question(55,53,"5 of 8 · After looking at the generated code","ABC","C","C",
    "Astra switched from A to C. A local closure can wait at the read. A closure that escapes or crosses tasks needs its value before it leaves.");
  question(56,55,"6 of 8 · Whose error does the caller get?","ABC","A","A");
  question(57,56,"7 of 8 · Can I call scoped indirectly?","ABC","B","B");
  question(58,57,"8 of 8 · What if a new task cannot start?","ABCD","D","D");
  for (const [name,entry] of lookup) {
    if (!entry.form) continue;
    for (const {title,options:rows,answer} of entry.form) {
      const index = rows.indexOf(answer);
      add(name,name,title,rows.map(r=>[r.replace(/^\(Recommended\) /,"")]),
        rows[0].startsWith("(Recommended)") ? "A" : null,index<0 ? null : key(index),"",false);
    }
  }
  return options;
}

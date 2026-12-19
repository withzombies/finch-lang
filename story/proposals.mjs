// These are the examples *in the earlier reply*. Keep the precise spelling of
// the draft, including code that was rejected. Our questions are reader aids.
import assert from "node:assert/strict";
const guide = {
  "review-14":["Two names refer to the same closure. Can the second call still hand off the socket?",[0],"again"],
  "review-17":["How many times can a helper call its argument?",[14,15,16],"serveOne"],
  "review-19":["Identical job types can hide very different captures.",[0,1,3],"count"],
  "review-21":["If a single assignment releases a hundred thousand connections, can the runtime promise bounded work?",[3,5],"connections"],
  "review-23":["The original task loses its last path to the cycle. An object inside it still retains the buffer.",[4],"buffer"],
  "review-26":["Replacing the field can trigger final cleanup on the old subscription.",[0,1],"newSubscription"],
  "review-28":["Each child updates one counter, then reads the other. Can both reads return zero?",[3,4],"first("],
  "review-30":["The largest integer, 1 and −1 arrive in completion order. The total fits. One intermediate sum might overflow.",[0],"parMap"],
  "review-33":["Two names share a position. What would happen if a struct implemented the same trait?",[0],"cursor"],
  "review-35":["A loop exits early. Another part of the program could still hold a reference to its cursor.",[0],"break"],
  "review-37":["One of several feeds refuses the connection. The others are already delivering events.",[0],"merge"],
  "review-39":["This connection belongs to the caller. Can the timeout use it?",[0],"connection"],
  "review-41":["Order creation may have succeeded, even though no reply reached the caller.",[0],"orders"],
  "review-42":["Three callers share one fetch. When the last caller leaves, only that fetch should stop.",[9],"withCancellation"],
  "review-43":["After comparing Erlang, Go and other runtimes, Astra sketched the typed error.",[18],"CancellationError"],
  "review-46":["The publisher could hold onto a checked-out connection forever. What exactly should cancel release?",[0,1],"cancel"],
  "review-47":["A load starts before a write, then finishes after the cache entry is invalidated.",[0],"profile"],
  "review-48":["Could another module add an unchecked constructor that sidesteps the author’s validation?",[0,1],"Interval"],
  "review-50":["Is Alice still in the dictionary?",[0],"Alice"],
  "review-51":["Both the user and the nickname can be absent.",[0],"nickname"],
  "review-52":["These two values have distinct meanings. A JSON null has only one spelling.",[0],"String??"],
  "review-53":["Is the first brace a trailing closure or the body of the if?",[1],"contains"],
  "review-54":["Should the wait happen when the closure is created or when it actually runs?",[0],"show"],
  "review-55":["Where the wait lands determines whether the fetch can overlap other work.",[1,2],"par let"],
  "review-56":["Both the parent and a child can fail. Which error leaves checkout?",[0],"checkout"],
  "review-57":["Calling through a variable still needs the compiler’s cleanup checks.",[1],"scoped"],
  "review-58":["If starting a child is fallible, even merging a few feeds might require error handling.",[1,2],"merge"],
  "a-61": ["Which of these values can two tasks reach safely?", [0], "requestCount"],
  "a-67": ["A service might fail to answer. Even if it answers, the database query might fail.", [2,3], "DbError"],
  "a-72": ["One value replaces the protected state. The other travels back to the caller.", [1], "reserved"],
  "a-77": ["What if `refresh` waits for a database while the cache is locked?", [0], "refresh"],
  "a-84": ["The socket can receive messages faster than the loop can handle them. Which messages should wait?", [1], "messages()"],
  "a-90": ["The child has finished reading. Can the parent now use a cheaper count when it appends?", [0], "appending(30)"],
  "a-93": ["A task has been granted a permit. It gets cancelled before it wakes up. Who returns the permit?", [0], "withPermit"],
  "a-97": ["Can the compiler tell if `finish` might suspend, even through another function?", [0,1], "finish("],
  "a-99": ["A subscription needs to unregister itself when its last reference disappears.", [0], "Subscription"],
  "a-108": ["These two strings look the same. Should they be equal?", [0], "301"],
  "a-110": ["The response goes over the wire. How do you keep a token out of the output?", [0], "AccessToken"],
  "a-117": ["Can a caller supply `5` in place of the declared default?", [0], "retries"],
  "a-119": ["A partial update can omit a name or explicitly clear it. How should a decoder tell them apart?", [0], "name"],
  "a-123": ["The factory can only succeed. Is there enough information to infer the error type?", [0], ".ok("],
  "parmap": ["The writer is ready for a record. Must it wait for the first one?", [0], "writer.write"],
  "a-131": ["One source can be much faster than the other. How many items should a merge buffer?", [0], "streams.merge"],
  "a-134": ["A thousand requests for one profile share a single fetch. What happens when the last waiter disconnects?", [0], "profiles.get"],
  "a-136": ["The timer can fire, or the fetch itself can fail. How should callers tell the difference?", [0], "withTimeout"]
};

export function proposals(story,lookup,options) {
  const result={};
  for (const [target,[question,indices,needle]] of Object.entries(guide)) {
    const step=story.find(s=>s.record===target);
    const source=options[target]?.at(-1).source;
    assert.ok(step && source && (source===step.lead || source===step.prior || target==="review-55"),target);
    const reply=lookup.get(source).replies.at(-1);
    const listings=[...reply.text.matchAll(/^\x60{3}(\w*)\n([^]*?)^\x60{3}/gm)];
    const samples=indices.map(i=>listings[i][2].trimEnd());
    assert.ok(samples.join("\n").includes(needle),target);
    result[target]={question,samples,elapsed:reply.elapsed};
  }
  for(const step of story.filter(s=>s.lead)) {
    assert.ok(result[step.record]||["a-13","a-18","a-25","a-114"].includes(step.record),step.record);
  }
  return result;
}

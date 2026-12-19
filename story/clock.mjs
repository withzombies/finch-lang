// All coordinates are elapsed seconds from the opening Astra request.
// Use the interval after a completed reply and before the next user input
// only when no other Finch session, worker, or commit is active. A quiet
// coordinator waiting on its workers does not count as a break.
const readingAllowance = 180;
const idle = [
  // Design book, checked across concurrent README and design sessions.
  [685,1178],[1746,2542],[3556,3891],[5001,5215],[5875,6943],
  [6970,7226],[7508,7724],[7778,8144],[9694,9976],[10174,10377],
  [13824,14078],[14999,15256],
  // Design review and the handoff after the last book revision.
  [26254,26445],[26537,26750],[27321,27562],[28045,28837],[30200,30459],
  [31169,31402],[32787,33069],
  // Completed /goal, the installed command-line tools, then the crawler
  // design discussion. No active assignee, other than the board monitor.
  [46137,65163],[69605,70076],[97134,97766],[97949,98204],[98631,99842],
  [99842,100050],[107103,114107],
  // The last rewrite finished before the language audit was requested.
  [117782,119734]
];
// The second sleep follows the last recorded answer. Until another Finch
// prompt arrives there is no interval to measure. The wake-up shares that
// answer's elapsed value and adds no time to the project.
export const pauses=idle.map(([from,to])=>[from+readingAllowance,to]);
export function validateClock(records,workers,replay,assert) {
  const marks=[...workers.map(r=>r.elapsed),...replay.map(c=>c.at),
    ...records.flatMap(e=>[e.elapsed,...e.replies.map(r=>r.elapsed)])].filter(Number.isInteger);
  for(const [i,[from,to]] of pauses.entries()) {
    assert.ok(from<to&&from>(pauses[i-1]?.[1]??-1));
    assert.ok(!marks.some(m=>m>from&&m<to),"Work inside a pause at "+from);
  }
}

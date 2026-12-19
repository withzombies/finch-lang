# The Making of Finch

[Open the story](https://the-making-of-finch.flaredolm5.chatgpt.site/) or [start the 33-stop tour](https://the-making-of-finch.flaredolm5.chatgpt.site/#tour). The presentation traces the historical design conversations. Use [The Finch Programming Language](../guide/src/intro.md) for the current language.

## Run offline

From the Finch repository root, use Node.js 20 or later. No package install is needed.

```sh
node story/build.mjs
node --test story/test.mjs
```

Open [target/story/index.html](../target/story/index.html) directly or copy that single file to another computer. The presentation, transcripts, verification reports, fonts, code samples, and animations are embedded. Outgoing links to the current guide and repository require a network connection. For a static host, publish only this generated HTML as `index.html`.

## Present the story

- Use the arrow keys, swipe, or drag the bottom rail. Press `T` for the timeline, `C` for the constellation or `S` for the swarm. Escape closes an open panel. From the story, Home returns to the cover and End jumps to the last exchange.
- Autoplay scrolls long prompts and steps through compiler examples. Scroll manually or tap an example to stop it. Sound is optional. The motion control honors the browser’s reduced motion preference.
- Choose **Tour ×** to stay on the same step and resume the complete story. The tour uses the same content and code as the chronological path.
- Share the address of the open step. For example, `#decisions` opens the early language brief, `#tour/review-55` opens the closure decision in the tour, `#feature-parallel` opens a star, and `#verification-3-2` opens the second finding in the third report.
- Tap the sleeper on the first night for a dream, or share dinner with the bees. On the [second night](https://the-making-of-finch.flaredolm5.chatgpt.site/#sleep-2), tap Ryan or choose **Wake up**. Each of the four morning questions opens to the original wording in Gemini’s [audit exchange](https://the-making-of-finch.flaredolm5.chatgpt.site/#audit).

## Story sources

| Files | What they contain |
| --- | --- |
| `../archive/gemini.txt` | The unmodified 66-exchange prologue. The embedded copy and download omit the date in the heading. The export does not identify suggested questions. |
| `records/astra.json` and `records/review.json` | 204 exchanges from planning, review and the parallel README conversations. The prompt order is global. Each reply belongs to its original thread. |
| `records/swarm.json` and `records/workers.json` | 70 implementation and review exchanges and 98 named worker assignments. Only project messages, reviewed for public sharing, belong here. |
| `scenes.mjs`, `route.mjs` and `player.js` | Milestones, titles, links, replay cues and the ordered tour. Use record IDs for links. |
| `copy.mjs`, `gemini.mjs` and `thread.js` | Light editing of displayed prompts, summaries of Gemini replies and access to the underlying turns. Repeated requests to continue a checklist move into the next step. The reader keeps the exchanges. |
| `design.mjs`, `options.mjs`, `proposals.mjs` and `changes.mjs` | Feature decisions, alternatives, the proposals behind them and forward links when the design changed. |
| `examples.mjs`, `records/snippets.json` and `diagnostics.js` | Code pinned to historical revisions and two reconstructed editor views based on the reported diagnostics. |
| `findings.mjs`, `records/verification.json` and `verification.js` | Eight editions of the verification report, 17 findings, and report downloads. Harness and proof counts stay separate. |
| [ART.md](ART.md) | Illustration credits and production prompts. This file is for maintainers and stays out of the HTML. |

## Active time

The web export has no timing information. The first Astra prompt is zero. The records store relative seconds only. `clock.mjs` lists intervals when a reply had finished and no other Finch task, worker or commit showed ongoing work. The clock counts the first three minutes of each interval, then pauses until the next prompt. Overlapping work counts once. The long crawl after “Yes, go” stays on the clock even when the coordinator is quiet.

The 27 measured pauses include the first night and dinner. The last prompt asks for an audit at 24h 08m. Its reply lands at 24h 14m. Ryan confirmed a second night’s sleep after that exchange. With no later project prompt in this edition, `#sleep-2` and `#morning` both keep the time of that reply. The four open questions come from the reply. The illustrations add no extra time or exchanges.

When extending the story, use the next Finch prompt to end the second sleep interval and check for intervening work. Keep the clock flat across the illustration. The swarm replay ends with the last worker outcome, which precedes the audit.

## Verify an edit

Rebuild and run the tests above. To compare the exhibits with the original Finch Git history, also run the commands below from a checkout with that history and Vim available.

```sh
node story/snapshots.mjs --check
node story/verification.mjs --check
node story/materials.mjs --check
```

Omit `--check` to regenerate those historical extracts after deliberately updating the pinned revisions. Inspect the changes before publishing. Keep the original Gemini archive and `book/gemini.md` intact. Keep personal paths, timestamps, raw session logs and editorial notes out of the presentation.

For a visual check, start both routes on a phone and a laptop. Try a decision with choices, follow a later revision and return, expand a swarm summary, switch a diagnostic to its fixed view, then compare the verification report with the linked exchange. Check the elapsed value on both sides of each break and let autoplay finish the final reply.

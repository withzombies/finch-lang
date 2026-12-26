# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

Those of a paused RFC stay in the RFC.

## [RFC 0042](0042-published-libraries.md): libraries published with a git tag

Proposed on 26 December 2026. Question 113 reverses question 1 of RFC 0036.

113. **May `finch.toml` name a release, a tag or a branch, and leave the commit to the lock?** Recommended: yes. This reverses question 1 of RFC 0036. A hash has no order, so two libraries cannot agree by hashes.
114. **Is a release a tag `vX.Y.Z` of the repository, with one version for all its packages?** Recommended: yes.
115. **Does Finch take the highest release that somebody names, and never a newer one by itself?** Recommended: yes. Builds then do not change with the date, and no solver is needed.
116. **Before 1.0, is the second number the breaking one?** Recommended: yes, as in Cargo. Every Finch library will be 0.x for some time, and they need a way to say "this breaks".
117. **Does the project still name every repository, with `add` and `update` writing and raising the entries?** Recommended: yes. One file then lists exactly what is built.
118. **One copy of each package in a program, also when two libraries need releases that break each other?** Recommended: yes, an error that names both. Two copies would give two types with one name.
119. **Does `finch publish` make the tag here and push only with `--push`?** Recommended: yes.
120. **May a published library name a commit, but not a branch?** Recommended: yes.
121. **Should `finch publish` refuse a version that does not fit the change in the public API?** Recommended: yes, after one release in which it only reports.
122. **Git only, and no archives over plain https?** Recommended: yes, for now.

Questions 105 to 112 are in the paused [RFC 0039](0039-locale-formats.md#unresolved-questions), all answered on 26 December 2026.

The next free number is 123.

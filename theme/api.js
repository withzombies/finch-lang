// Enhance a static, offline book. Links, signatures and examples work
// without JavaScript. All search data is embedded on the index page.
(() => {
    "use strict";
    const one = (root, selector) => root.querySelector(selector);
    const all = (root, selector) => Array.from(root.querySelectorAll(selector));
    const normalize = s => s.toLowerCase().trim().replace(/\(\)$/, "");
    const total = n => n + (n === 1 ? " match" : " matches");
    const main = one(document, "main");
    if (!main) return;

    // A chapter may already supply a filename and instructions. Add a
    // language to the remaining listings, skipping inline API declarations.
    const languages = {
        finch: "Finch", rust: "Rust", python: "Python", go: "Go", swift: "Swift",
        ruby: "Ruby", lua: "Lua", vim: "Vimscript", sh: "Shell", bash: "Bash",
        toml: "TOML", json: "JSON", javascript: "JavaScript", sql: "SQL",
    };
    for (const code of all(main, 'pre:not(.api-signature) > code[class*="language-"]')) {
        const pre = code.parentElement;
        if (pre.previousElementSibling?.matches(".listing-label")) continue;
        const lang = code.className.match(/\blanguage-([\w+-]+)/)?.[1];
        if (!lang) continue;
        const label = document.createElement("div");
        label.className = "listing-label";
        const title = document.createElement("strong");
        title.textContent = lang === "text"
            ? (code.textContent.includes("├──") ? "Project layout" : "Output")
            : languages[lang] || lang;
        label.append(title);
        pre.before(label);
    }

    function installFinder(box, data) {
        const input = one(box, "input");
        const status = one(box, "[role=status]");
        const output = one(box, "ol");
        const corpus = JSON.parse(data.textContent).map(([module, symbol, id, kind]) => {
            const term = normalize(symbol).split("(")[0];
            const tail = term.split(".").pop();
            return {module, symbol, id, kind, term, tail, path: module + "." + term};
        });
        const limit = 30;
        function search() {
            const q = normalize(input.value);
            output.replaceChildren();
            status.textContent = "";
            if (!q) return;
            const words = q.split(/\s+/);
            const score = item => {
                if (item.term === q || item.path === q) return 0;
                if (item.tail === q) return 1;
                if (item.term.startsWith(q)) return 2;
                if (item.tail.startsWith(q)) return 3;
                if (item.path.startsWith(q)) return 4;
                return 5;
            };
            const hits = corpus.filter(row => words.every(word =>
                row.path.includes(word) || normalize(row.module + "." + row.symbol).includes(word)));
            hits.sort((a, b) => score(a) - score(b) || a.path.length - b.path.length);
            status.textContent = !hits.length ? "No matches. Try a shorter name or a module."
                : hits.length > limit ? "Showing " + limit + " of " + hits.length + " matches. Type more to narrow the list."
                : total(hits.length);
            for (const hit of hits.slice(0, limit)) {
                const row = document.createElement("li");
                const link = document.createElement("a");
                link.href = hit.module + ".html#" + hit.id;
                const name = document.createElement("code");
                name.textContent = hit.symbol;
                const group = document.createElement("span");
                group.textContent = hit.module + " · " + hit.kind;
                link.append(name, group);
                row.append(link);
                output.append(row);
            }
        }
        box.hidden = false;
        input.addEventListener("input", search);
        box.addEventListener("keydown", event => {
            const choices = [input, ...all(output, "a")];
            const current = choices.indexOf(document.activeElement);
            if (current < 0) return;
            if (event.key === "Escape") {
                input.value = "";
                search();
                input.focus();
            } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                event.preventDefault();
                const next = current + (event.key === "ArrowDown" ? 1 : -1);
                choices[Math.min(choices.length - 1, Math.max(0, next))].focus();
            } else if (event.key === "Enter" && current === 0 && choices[1]) {
                event.preventDefault();
                choices[1].click();
            }
        });
        window.addEventListener("pageshow", search);
        if (location.hash === "#api-query") input.focus();
    }

    // A matched type keeps its methods. A matched method keeps the type
    // declaration, so the receiver is always visible.
    function installFilter(box, reference) {
        const input = one(box, "input");
        const status = one(box, "[role=status]");
        const names = new Map(all(reference, "[data-symbol]").map(row => {
            const sig = one(row, ".api-signature").textContent;
            return [row, normalize(row.dataset.symbol + " " + sig)];
        }));
        function update() {
            const text = normalize(input.value);
            const words = text.replace(/^\./, "").split(/\s+/);
            const matches = row => words.every(word => names.get(row).includes(word));
            let count = 0;
            for (const entry of all(reference, ".api-entry")) {
                const keep = matches(entry);
                let child = false;
                if (keep) count++;
                for (const member of all(entry, ".api-member")) {
                    const found = matches(member);
                    if (found) count++;
                    member.hidden = !keep && !found;
                    child ||= found;
                }
                const details = one(entry, ".api-impl");
                if (details) {
                    details.hidden = !keep && !one(details, ".api-member:not([hidden])");
                    if (text) details.open = !keep && !details.hidden;
                }
                entry.hidden = !keep && !child;
            }
            for (const heading of all(reference, "h2,h4")) {
                let next = heading.nextElementSibling;
                while (next && next.tagName !== heading.tagName && next.hidden) {
                    next = next.nextElementSibling;
                }
                heading.hidden = !next || next.tagName === heading.tagName;
            }
            status.textContent = !text ? "" : !count ? "No matching declarations in this module." : total(count);
        }
        function reset() {
            input.value = "";
            update();
        }
        input.addEventListener("input", update);
        input.addEventListener("keydown", event => {
            if (event.key === "Escape") reset();
        });
        one(main, ".api-jump").addEventListener("click", event => {
            if (event.target.closest('a[href^="#"]')) reset();
        });
        function revealMember() {
            const target = document.getElementById(location.hash.slice(1));
            if (!target) return;
            const hidden = target.closest("[hidden]");
            const details = target.closest("details");
            if (hidden) reset();
            if (details) details.open = true;
            if (hidden || details) target.scrollIntoView();
        }
        window.addEventListener("hashchange", revealMember);
        revealMember();
        window.addEventListener("pageshow", update);
        box.hidden = false;
    }

    // Keep the source tables and their headers available to screen readers.
    // In the guide, give long signatures their own line alongside cleanup rules.
    const library = /\/stdlib\/|\/coming-from\.html$/.test(location.pathname);
    if (library) main.classList.add("library-guide");
    if (library || /\/projects\/|\/rust-[^/]+\.html$/.test(location.pathname) || one(main, ".turns")) {
        main.classList.add("guide-tables");
        for (const table of all(main, "table")) {
            const labels = all(table, "thead th").map(cell => cell.textContent.trim());
            if (labels.length < 2 || labels.some(label => !label)) continue;
            const cleanup = labels.length === 4 && labels[1] === "Signature" && labels[2].includes("onExit");
            table.classList.add(cleanup ? "cleanup-table" : "library-table");
            for (const row of all(table, "tbody tr")) {
                Array.from(row.cells).forEach((cell, i) => { cell.dataset.label = labels[i] || ""; });
                if (cleanup) {
                    for (const code of all(row.cells[1], "code")) code.classList.add("language-finch");
                }
            }
        }
    }
    // The print view combines every chapter and needs no search widgets.
    if (all(main, ".api-reference").length > 1) return;
    const finder = one(main, ".api-finder");
    const data = one(main, "#finch-symbols");
    const filter = one(main, ".api-filter");
    const reference = one(main, ".api-reference");
    if (finder && data) {
        main.classList.add("library-index");
        installFinder(finder, data);
    }
    if (filter && reference) {
        main.classList.add("library-module");
        installFilter(filter, reference);
    }
})();

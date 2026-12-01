// The desktop profile's webtooling phase (tests/bench/run_desktop.py; not part of the Web Tooling Benchmark): the runner
// adds it to the benchmark's browser page after browser.js. It starts the suite as a user does, by clicking the page's
// "Start test" link, and when the suite completes clicks "Test again", ?runs=N times in all on the same page. It
// watches the page as a user sees it (every 250 ms: the status line's "Running iteration K of TOOL", each result
// cell's runs/s) and POSTs what changes to serve.py, which prints it: /log {wtb: "run" | "iter" | "tool" | "error"}
// and, after the last run, /done.
(function () {
    const runs = Number(new URLSearchParams(location.search).get("runs") || 2);
    const t0 = performance.now();
    const ms = () => Math.round(performance.now() - t0);
    function post(path, obj) {
        try {
            const x = new XMLHttpRequest();
            x.open("POST", path, false);
            x.send(JSON.stringify(obj));
        } catch (e) {}
    }
    window.addEventListener("error", (e) => post("/log", { wtb: "error", error: String(e.message), at: `${e.filename}:${e.lineno}` }));
    let run = 0, seen = {}, status = "";
    function click() {
        const a = document.querySelector("#status a");
        if (!a || !window.automated) return false;
        run++; seen = {}; window.automated.completed = false;
        post("/log", { wtb: "run", run, link: a.textContent, t: ms() });
        a.click();
        return true;
    }
    function poll() {
        const s = (document.getElementById("status") || {}).textContent || "";
        if (s !== status) {
            status = s;
            const m = /Running iteration (\d+) of ([\w-]+)/.exec(s);
            if (m) post("/log", { wtb: "iter", run, tool: m[2], iter: Number(m[1]), t: ms() });
        }
        for (const td of document.querySelectorAll('td[id^="results-cell-"]')) {
            const name = td.id.slice("results-cell-".length), v = parseFloat(td.textContent);
            if (!isNaN(v) && !(name in seen)) { seen[name] = v; post("/log", { wtb: "tool", run, tool: name, hz: v, t: ms() }); }
        }
        if (run === 0) click();
        else if (window.automated.completed && document.querySelector("#status a")) {
            if (run >= runs) { post("/done", { wtb: "done", runs: run, t: ms(), ua: navigator.userAgent }); return; }
            click();
        }
        setTimeout(poll, 250);
    }
    window.addEventListener("load", () => { post("/log", { wtb: "loaded", runs, t: ms() }); setTimeout(poll, 250); });
})();

"use strict";

const $ = (id) => document.getElementById(id);

/** An element with text or children. Names of files are only ever set as text, never as HTML. */
function el(tag, attributes = {}, ...children) {
  const made = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) {
    if (typeof value === "function") made.addEventListener(name, value);
    else if (value !== null && value !== false) made.setAttribute(name, value === true ? "" : value);
  }
  made.append(...children);
  return made;
}

const number = new Intl.NumberFormat("en");
const counted = (count, one, many) => `${number.format(count)} ${count === 1 ? one : many}`;
const files = (count) => counted(count, "video file", "video files");
const capital = (text) => text.charAt(0).toUpperCase() + text.slice(1);

const SIGNS = { broken: "✗", waiting: "!", unchecked: "⚠", healthy: "✓" };
const sign = (mark) => el("span", { class: `sign ${mark}`, "aria-hidden": "true" }, SIGNS[mark] ?? "·");

function size(bytes) {
  for (const [unit, factor] of [["TB", 1e12], ["GB", 1e9], ["MB", 1e6], ["kB", 1e3]]) {
    if (bytes >= factor) return `${(bytes / factor).toFixed(2)} ${unit}`;
  }
  return `${bytes} B`;
}

function span(seconds) {
  const minutes = Math.round(seconds / 60);
  if (minutes < 1) return "less than a minute";
  const hours = Math.floor(minutes / 60);
  return hours ? `${number.format(hours)} h ${minutes % 60} min` : `${minutes} min`;
}

const DAY = 864e5;
const clock = (at) => new Date(at).toLocaleTimeString("en", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });

/** The day something happened, in the time of this machine: Today, Yesterday, Dec 24, Dec 24, 2025. */
function day(at) {
  const date = new Date(at);
  const midnight = (of) => new Date(of.getFullYear(), of.getMonth(), of.getDate());
  const ago = Math.round((midnight(new Date()) - midnight(date)) / DAY);
  if (ago === 0) return "Today";
  if (ago === 1) return "Yesterday";
  const year = date.getFullYear() === new Date().getFullYear() || ago < 300 ? undefined : "numeric";
  return date.toLocaleDateString("en", { month: "short", day: "numeric", year });
}

/* ---- the collection ---- */

let collection = null;
const row = (label) => collection.rows.find((row) => row.label === label)?.count ?? 0;

/** The states a file is in, as reel status calls them, each with its colour in the ring. */
const STATES = {
  "damaged": "#ff8a75",
  "sidecar unusable": "#e0a3ff",
  "changed since the check": "#f5c451",
  "checked by an older reel": "#d9a032",
  "not checked": "#8496a6",
  "not fully checked": "#7ea2f0",
  "healthy": "#2a7560",
};
/** Not a state of its own: the file is in one of those above as well. */
const COPY = "copy waits for review";

const AGES = {
  "up to 7 days ago": ["#c9f1f5", 7],
  "up to 30 days": ["#93d8e2", 30],
  "up to 90 days": ["#5fb4c2", 90],
  "up to a year": ["#3d8797", 365],
  "over a year": ["#2b5f6e", Infinity],
  "never, or changed since": ["#8496a6", NaN],
};
const NEVER = "never, or changed since";

function ageOf(file) {
  if (!file.last) return NEVER;
  const days = (Date.parse(collection.now) - Date.parse(file.last)) / DAY;
  return Object.keys(AGES).find((name) => days <= AGES[name][1]) ?? NEVER;
}

/** Takes a fresh answer and adds to each file what the page sorts and searches by. */
function take(fresh) {
  collection = fresh;
  for (const file of collection.files) {
    const cut = file.name.lastIndexOf("/");
    file.base = file.name.slice(cut + 1);
    file.folder = cut < 0 ? collection.path : `${collection.path}/${file.name.slice(0, cut)}`;
    file.age = ageOf(file);
    file.type = file.base.slice(file.base.lastIndexOf(".") + 1).toLowerCase();
    file.sought = `${file.folder}/${file.base}`.toLowerCase();
  }
}

/* ---- what the address says: the view, the filters and the chosen file ---- */

const FACETS = ["state", "age", "type"];
let chosen;

function readAddress() {
  const asked = new URLSearchParams(location.search);
  chosen = { view: asked.get("view") === "files" ? "files" : "overview", query: asked.get("q") ?? "", file: asked.get("file") };
  for (const facet of FACETS) chosen[facet] = new Set(asked.getAll(facet));
}

/** Changes what is chosen; every step but typing is one the back button takes back. */
function choose(change, step = true) {
  chosen = { ...chosen, ...change };
  const asked = new URLSearchParams();
  if (chosen.view === "files") {
    asked.set("view", "files");
    if (chosen.query) asked.set("q", chosen.query);
    for (const facet of FACETS) for (const name of chosen[facet]) asked.append(facet, name);
    if (chosen.file) asked.set("file", chosen.file);
  }
  const address = `${location.pathname}${asked.size ? `?${asked}` : ""}`;
  history[step ? "pushState" : "replaceState"](null, "", address);
  show();
}

const NO_FILTER = () => ({ query: "", state: new Set(), age: new Set(), type: new Set() });
const only = (facet, name) => choose({ ...NO_FILTER(), view: "files", file: null, [facet]: new Set([name]) });
const openFile = (name) => choose({ view: "files", file: name });

/* ---- commands to take to the terminal ---- */

/** A path as it can be pasted into a shell. */
const quoted = (path) => (/^[\w/.,:@%+=-]+$/.test(path) ? path : `'${path.replaceAll("'", "'\\''")}'`);

function command(text) {
  const code = el("code", { tabindex: "0" }, text);
  const button = el("button", { type: "button", class: "copy", click: async () => {
    try {
      await navigator.clipboard.writeText(text);
      button.textContent = "Copied";
    } catch {
      // Browsers keep the clipboard from a page that came over the network without encryption.
      getSelection().selectAllChildren(code);
      button.textContent = "Selected, now press Ctrl+C";
    }
    setTimeout(() => { button.textContent = "Copy"; }, 3000);
  } }, "Copy");
  return el("div", { class: "command" }, code, button);
}

/* ---- the ring ---- */

function circle(radius, attributes, title) {
  const made = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  for (const [name, value] of Object.entries({ cx: 220, cy: 220, r: radius, pathLength: 360, transform: "rotate(-90 220 220)", ...attributes })) {
    made.setAttribute(name, value);
  }
  if (title) {
    const said = document.createElementNS("http://www.w3.org/2000/svg", "title");
    said.textContent = title;
    made.append(said);
  }
  return made;
}
const RADIUS = 174;
const face = () => [circle(210, { class: "scale" }), circle(RADIUS, { class: "track" })];

/**
 * The slices of one circle. None that counts anything is narrower than `least` degrees, or three
 * files in thousands could not be seen; the largest gives up the room. The counts stand beside it.
 */
function slices(radius, entries, least, facet) {
  const all = entries.reduce((sum, [, count]) => sum + count, 0);
  const wide = entries.map(([, count]) => (count ? Math.max(least, count / all * 360) : 0));
  wide[wide.indexOf(Math.max(...wide))] -= wide.reduce((sum, width) => sum + width, 0) - 360;
  let start = 0;
  return entries.flatMap(([name, count, colour], index) => {
    if (!count) return [];
    const gap = count === all ? 0 : 1.4;
    const slice = circle(radius, {
      class: facet === "age" ? "age" : name === "damaged" ? "slice damaged" : "slice",
      stroke: colour,
      "stroke-dasharray": `${wide[index] - gap} 360`,
      "stroke-dashoffset": -start,
    }, `${capital(name)}: ${number.format(count)}`);
    // For the mouse; the legend beside the ring has a button for each.
    slice.addEventListener("click", () => only(facet, name));
    start += wide[index];
    return [slice];
  });
}

function legend(list, entries, facet) {
  list.replaceChildren(...entries.filter(([, count]) => count).map(([name, count, colour]) => {
    const chip = el("span", { class: "chip", "aria-hidden": "true" });
    chip.style.background = colour;
    return el("li", {}, el("button", { type: "button", "data-key": name, click: () => only(facet, name) },
      chip, el("span", {}, capital(name)), el("span", { class: "count" }, number.format(count))));
  }));
}

/* ---- overview ---- */

function tellStanding() {
  const all = collection.files.length;
  const states = Object.entries(STATES).map(([name, colour]) => [name, row(name), colour]);
  const ages = Object.entries(AGES).map(([name, [colour]]) => [name, collection.files.filter((file) => file.age === name).length, colour]);
  $("ring").replaceChildren(...face(), ...slices(RADIUS, states, 7, "state"), ...slices(136, ages, 4, "age"));
  $("ring").setAttribute("aria-label", states.filter(([, count]) => count).map(([name, count]) => `${count} ${name}`).join(", "));
  $("healthy").textContent = number.format(row("healthy"));
  $("healthy-of").textContent = `of ${files(all)} healthy`;
  const copies = collection.files.filter((file) => file.copy).length;
  legend($("states"), [...states, [COPY, copies, "transparent"]], "state");
  legend($("ages"), ages, "age");
}

/** As many findings as anybody scrolls through here; the list of files has the rest. */
const LISTED = 100;
const nameOf = (path) => path.startsWith(`${collection.path}/`) ? path.slice(collection.path.length + 1) : path;

function tellNeeds() {
  const found = collection.findings;
  const entry = (mark, key, title, text, click) => el("li", {},
    el("button", { type: "button", class: "entry", "data-key": key, click }, sign(mark), el("strong", {}, title), el("small", {}, text)));
  const entries = found.slice(0, LISTED).map((finding) => {
    const name = nameOf(finding.file);
    return entry(finding.mark, name, name.slice(name.lastIndexOf("/") + 1), finding.finding, () => openFile(name));
  });
  if (found.length > LISTED) {
    entries.push(entry("plain", " more", `${number.format(found.length - LISTED)} more`, "Show them all in the list", () =>
      choose({ ...NO_FILTER(), view: "files", file: null, state: new Set(["damaged", "sidecar unusable"]) })));
  }
  const copies = row("waiting copies");
  if (copies) {
    entries.push(entry("waiting", " copies", `${counted(copies, "copy waits", "copies wait")} for your review`,
      "Repaired or with chapters, beside the originals", () => only("state", COPY)));
  }
  if (!entries.length) {
    const none = row("not checked") === collection.files.length;
    entries.push(el("li", { class: "entry" }, sign(none ? "plain" : "healthy"),
      el("strong", {}, none ? "Nothing known yet" : "Nothing"),
      el("small", {}, none ? "No video file has been checked" : "No damage found in what was checked")));
  }
  $("needs").replaceChildren(...entries);
}

/** The reports that can be read; one cut short by a full disk is passed over. */
function reports() {
  return collection.runs.flatMap((text) => {
    try {
      const run = JSON.parse(text);
      return Array.isArray(run.rows) && !Number.isNaN(Date.parse(run.started)) ? [run] : [];
    } catch {
      return [];
    }
  });
}

function tellRuns() {
  const runs = reports();
  const entries = runs.map((run) => {
    const count = (label) => run.rows.find((row) => row.label === label)?.count ?? 0;
    const found = count("new findings");
    const said = [];
    if (found) said.push(counted(found, "new finding", "new findings"));
    said.push(`${number.format(count("checked"))} checked`);
    const left = count("still due – the next run goes on");
    if (left) said.push(`${number.format(left)} still due`);
    const took = run.ended ? span((Date.parse(run.ended) - Date.parse(run.started)) / 1000) : "";
    return el("li", { class: "entry" }, sign(found ? "broken" : run.stopped || run.exit === 2 ? "waiting" : "healthy"),
      el("strong", {}, `${day(run.started)}, ${clock(run.started)}`), el("span", { class: "time" }, took),
      el("small", {}, said.join(", ")), run.stopped ? el("small", {}, `Stopped early: ${run.stopped}`) : "");
  });
  $("runs").replaceChildren(...(entries.length ? entries
    : [el("li", { class: "entry" }, sign("plain"), el("strong", {}, "No run yet"), el("small", {}, "Every reel run leaves its report here"))]));

  const last = $("last-run");
  if (collection.running_since) last.replaceChildren(sign("healthy"), `A run is at work since ${clock(collection.running_since)}`);
  else if (runs.length) {
    const when = day(runs[0].started);
    last.textContent = `Last run ${/^[TY]/.test(when) ? when.toLowerCase() : when} at ${clock(runs[0].started)}`;
  } else last.textContent = "";
}

function tellNext() {
  let why = "";
  let text = "";
  if (collection.next) {
    text = collection.next.replace(/  \([^()]*\)$/, "");
    why = `Next step: ${{
      show: "look at the newest finding",
      repair: "repair what reel knows a remedy for",
      review: "look at the waiting copies",
      run: `check what is new or has changed${text.includes(" --budget 2h ") ? ", two hours at a time; without --budget until all is done" : ""}. A run also writes chapters into files without them, unless they are switched off`,
      check: "check what is new or has changed",
      chapters: "write chapters where there are none",
    }[text.split(" ")[1]] ?? "run this in a terminal"}`;
  }
  $("next").replaceChildren(...(text ? [el("p", { class: "why" }, why), command(text)] : ["Nothing to do right now."]));

  const { full_check: full, old_originals: old } = collection;
  const said = [];
  if (full.files) {
    let left = `${files(full.files)} (${size(full.bytes)}) still to check in full`;
    if (full.seconds !== null) left += `, about ${span(full.seconds)}`;
    if (full.runs !== null) left += ` or ${counted(full.runs, "run", "runs")}`;
    said.push(`${left}.`);
  }
  if (row("bitrot check due")) said.push(`${number.format(row("bitrot check due"))} due for a bitrot check.`);
  if (row("structure check due")) said.push(`${number.format(row("structure check due"))} due for a structure check.`);
  if (old.count) said.push(`${counted(old.count, "old original", "old originals")} kept (${size(old.bytes)})${old.first_expires ? `, the first until ${day(old.first_expires)}` : ""}.`);
  $("open").textContent = said.join(" ");
}

/* ---- the list of video files ---- */

const valuesOf = (file, facet) => (facet === "state" && file.copy ? [file.state, COPY] : [file[facet]]);

function passes(file, except) {
  return FACETS.every((facet) => facet === except || !chosen[facet].size || valuesOf(file, facet).some((value) => chosen[facet].has(value)))
    && chosen.query.toLowerCase().split(/\s+/).every((word) => file.sought.includes(word));
}

/** Each option tells how many files it would show with the other filters as they are. */
function tellFacets() {
  const types = [...new Set(collection.files.map((file) => file.type))].sort();
  const groups = [
    ["state", "State", [...Object.entries(STATES), [COPY, "transparent"]]],
    ["age", "Last checked", Object.entries(AGES).map(([name, [colour]]) => [name, colour])],
    ["type", "Type", types.map((name) => [name, "transparent"])],
  ];
  $("facets").replaceChildren(...groups.flatMap(([facet, title, options]) => {
    const has = new Map();
    const counts = new Map();
    for (const file of collection.files) {
      const fits = passes(file, facet);
      for (const value of valuesOf(file, facet)) {
        has.set(value, true);
        if (fits) counts.set(value, (counts.get(value) ?? 0) + 1);
      }
    }
    const offered = options.filter(([name]) => has.has(name) || chosen[facet].has(name));
    // One type only is nothing to choose from.
    if (facet === "type" && offered.length < 2) return [];
    return [el("fieldset", {}, el("legend", {}, title), ...offered.map(([name, colour]) => {
      const chip = el("span", { class: "chip", "aria-hidden": "true" });
      chip.style.background = colour;
      return el("label", {},
        el("input", { type: "checkbox", "data-key": `${facet} ${name}`, checked: chosen[facet].has(name), change: (event) => {
          const next = new Set(chosen[facet]);
          if (event.target.checked) next.add(name); else next.delete(name);
          choose({ [facet]: next });
        } }),
        chip, el("span", {}, facet === "type" ? name : capital(name)), el("span", { class: "count" }, number.format(counts.get(name) ?? 0)));
    }))];
  }));
}

/** Rows drawn at once; more follow as the list is scrolled, so ten thousand cost nothing. */
const PIECE = 100;
let listed = [];

function drawRows(count) {
  const rows = $("rows");
  rows.append(...listed.slice(rows.children.length, count).map((file) => el("tr", { "data-name": file.name },
    el("th", { scope: "row" }, el("button", { type: "button", "data-key": file.name }, file.base), el("div", { class: "folder" }, file.folder)),
    el("td", {}, sign(file.mark), capital(file.state), file.copy ? el("div", { class: "folder" }, capital(COPY)) : ""),
    el("td", {}, file.last ? day(file.last) : "–"),
    el("td", {}, size(file.size)))));
}

function tellFiles(keep) {
  listed = collection.files.filter((file) => passes(file));
  const drawn = keep ? Math.max(PIECE, $("rows").children.length) : PIECE;
  $("rows").replaceChildren();
  drawRows(drawn);
  markChosen();
  const filtered = chosen.query || FACETS.some((facet) => chosen[facet].size);
  $("none").hidden = listed.length > 0;
  $("shown").textContent = filtered ? `${number.format(listed.length)} of ${files(collection.files.length)}` : files(listed.length);
  $("clear").hidden = !filtered;
}

function markChosen() {
  for (const line of $("rows").children) line.toggleAttribute("aria-current", line.dataset.name === chosen.file);
}

/* ---- one video file ---- */

let told = null;
let toldAs = "";

/** A heading and its rows, leaving out what is not known; nothing at all without a row. */
function facts(title, rows) {
  const known = rows.filter(([, value]) => value !== undefined && value !== null && value !== "");
  if (!known.length) return [];
  return [el("h3", {}, title), el("dl", {}, ...known.flatMap(([name, value]) => [el("dt", {}, name), el("dd", {}, value)]))];
}

const moment = (at) => (Number.isNaN(Date.parse(at)) ? at : `${day(at)}, ${clock(at)}`);

const DID = { check: "Checked", review: "Copy accepted", undo: "Change taken back", chapters: "Chapters written", repair: "Repaired" };

/** What the sidecar holds, for a person: the newest first where there is an order. */
function sidecarParts({ file = {}, facts: known = {}, health = {}, chapters, repair, undo = [], history = [] }, path) {
  const size_ = typeof file.size === "number" ? size(file.size) : undefined;
  const picture = known.codec && [known.codec, known.width && `${known.width} × ${known.height}`].filter(Boolean).join(", ");
  const sum = file.checksum;
  const changes = [
    chapters && ["Chapters", `${moment(chapters.at)}${chapters.marks ? `, ${counted(chapters.marks, "mark", "marks")}` : ""}`],
    repair && ["Repair", `${moment(repair.at)}${repair.recipes?.length ? `, ${repair.recipes.join(", ")}` : ""}`],
  ].filter(Boolean);
  const parts = [
    ...facts("Content", [
      ["Length", known.duration === undefined ? undefined : span(known.duration)],
      ["Picture", picture],
      ["Audio", known.audio === undefined ? undefined : counted(known.audio, "track", "tracks")],
      ["Subtitles", known.subtitles === undefined ? undefined : counted(known.subtitles, "track", "tracks")],
      ["Chapters", known.chapters],
      ["Size", size_],
      ["Modified", file.mtime && moment(file.mtime)],
      ["Not readable", known.error],
    ]),
    ...facts("Last check", [
      ["Level", health.level && capital(health.level)],
      ["When", health.at && moment(health.at)],
      ["Took", health.seconds === undefined ? undefined : span(health.seconds)],
      ["Checked by", health.tool],
    ]),
    ...facts("Checksum", [["Taken", sum?.at && moment(sum.at)], [sum?.algorithm, sum?.value && el("code", {}, sum.value)]]),
    ...facts("Changed by reel", changes),
  ];
  if (undo.length) {
    parts.push(...facts("Ways back", [...undo].reverse().map((way) => [capital(way.did ?? "?"),
      `${moment(way.at)}${way.original ? ", the old original is kept" : ""}`])),
    el("p", { class: "why" }, "Take the last change back"), command(`reel undo ${path}`));
  }
  if (history.length) {
    parts.push(el("h3", {}, "History"), el("ol", { class: "history" }, ...[...history].reverse().map((line) => el("li", {},
      sign(line.error ? "broken" : "healthy"),
      el("span", {}, line.did === "check" && line.level ? `${capital(line.level)} check` : DID[line.did] ?? line.did ?? "?"),
      el("span", { class: "time" }, moment(line.at)),
      line.error ? el("small", {}, line.error) : ""))));
  }
  return parts;
}

async function tellDetail() {
  const file = chosen.view === "files" && chosen.file;
  $("detail").hidden = !file;
  if (!file) { told = null; toldAs = ""; return; }
  const cut = file.lastIndexOf("/");
  $("detail-name").textContent = file.slice(cut + 1);
  $("detail-folder").textContent = cut < 0 ? collection.path : `${collection.path}/${file.slice(0, cut)}`;
  if (told !== file) { $("detail-told").replaceChildren(); $("detail").scrollTop = 0; }
  told = file;
  let parts;
  try {
    const answer = await ask(`/api/file?path=${encodeURIComponent(file)}`);
    // Nothing new: whoever reads or selects something there is not disturbed.
    const as = JSON.stringify([file, answer]);
    if (told !== file || as === toldAs) return;
    toldAs = as;
    const { state, next, sidecar } = answer;
    const path = quoted(`${collection.path}/${file}`);
    parts = state.map(({ mark, text }) => (mark === "plain" ? el("p", { class: "told" }, text.trim()) : el("p", { class: "state" }, sign(mark),
      // Level and time of the check have their place below.
      capital(text.replace(/ · \S+ check \d{4}-\d\d-\d\d \d\d:\d\d/, "")))));
    const step = next?.replace(/  \([^()]*\)$/, "");
    if (step) parts.push(el("p", { class: "why" }, "Next step"), command(step));
    if (sidecar) {
      if (collection.files.find((one) => one.name === file)?.state === "changed since the check") {
        parts.push(el("p", { class: "why" }, "The file has changed since. This is what reel knew before:"));
      }
      parts.push(...sidecarParts(sidecar, path));
    }
    parts.push(el("h3", {}, "Look closer"), el("p", { class: "why" }, "Check it now in full, every complaint with its time"), command(`reel show ${path}`));
  } catch (error) {
    toldAs = "";
    parts = [el("p", { class: "state" }, error.message)];
  }
  // Another file may have been chosen while this answer was on its way.
  if (told === file) keeping(() => $("detail-told").replaceChildren(...parts));
}

/* ---- the page ---- */

/** Draws anew and leaves the focus and the scroll position where they were. */
function keeping(draw) {
  const places = [...document.querySelectorAll(".scroll")].map((area) => [area, area.scrollTop]);
  const active = document.activeElement;
  const area = active?.dataset.key !== undefined && active.closest("[id]:not([data-key])");
  const key = active?.dataset.key;
  draw();
  for (const [place, top] of places) place.scrollTop = top;
  if (area && !active.isConnected) {
    [...area.querySelectorAll("[data-key]")].find((one) => one.dataset.key === key)?.focus({ preventScroll: true });
  }
}

let drawn = {};

function show(fresh = false) {
  const before = drawn;
  drawn = chosen;
  const some = collection.files.length > 0;
  $("reading").hidden = true;
  $("views").hidden = !some;
  $("nothing").hidden = some;
  $("overview").hidden = !some || chosen.view !== "overview";
  $("files").hidden = !some || chosen.view !== "files";
  $("version").textContent = collection.version;
  $("path").textContent = collection.path;
  document.title = `${collection.path.split("/").pop() || "/"} – reel`;
  if (!some) {
    $("nothing-command").textContent = `reel browser --ext mkv ${quoted(collection.path)}`;
    tellRuns();
    return;
  }
  $("to-overview").toggleAttribute("aria-current", chosen.view === "overview");
  $("to-files").toggleAttribute("aria-current", chosen.view === "files");
  if ($("query").value !== chosen.query) $("query").value = chosen.query;
  const filters = fresh || before.query !== chosen.query || FACETS.some((facet) => before[facet] !== chosen[facet]);
  keeping(() => {
    if (fresh) {
      tellStanding();
      tellNeeds();
      tellRuns();
      tellNext();
    }
    if (filters) {
      tellFacets();
      tellFiles(fresh);
    }
    markChosen();
  });
  if (filters && !fresh) $("table").scrollTop = 0;
  if (fresh || before.file !== chosen.file || before.view !== chosen.view) tellDetail();
  if (!fresh && chosen.file && before.file !== chosen.file) $("detail").focus({ preventScroll: true });
}

function trouble(text) {
  $("trouble").hidden = !text;
  if ($("trouble").textContent !== text) $("trouble").textContent = text;
}

async function ask(target) {
  let response;
  try {
    response = await fetch(target);
  } catch {
    throw new Error("reel does not answer. It may have been stopped: start reel browser again in the terminal.");
  }
  const answer = await response.json();
  if (!response.ok) throw new Error(answer.error);
  return answer;
}

/** Tells how far the first look has come, until it is over. */
async function tellReading(over) {
  $("reading-ring").replaceChildren(...face());
  const draw = (read, total) => {
    // Still looking for the files, or just done: what is drawn stays, ring and numbers alike.
    if (!total) return;
    $("reading-ring").replaceChildren(...face(), circle(RADIUS, { class: "done", "stroke-dasharray": `${read / total * 360} 360` }));
    $("reading-count").textContent = number.format(read);
    $("reading-text").textContent = `of ${files(total)} read`;
    $("reading-bar").setAttribute("aria-valuemax", total);
    $("reading-bar").setAttribute("aria-valuenow", read);
  };
  while (!over()) {
    try {
      const { read, total } = await ask("/api/progress");
      if (!over()) draw(read, total);
    } catch {
      return;
    }
    await new Promise((wake) => setTimeout(wake, 100));
  }
}

const CALM = 60_000;
const DURING_A_RUN = 10_000;
let timer;
let asked = 0;

/** Asks anew while somebody looks: a tab in the background must not keep the disks awake. */
async function refresh() {
  clearTimeout(timer);
  if (document.hidden) return;
  asked = Date.now();
  let over = false;
  if (!collection) tellReading(() => over);
  try {
    take(await ask("/api/collection"));
    trouble("");
    show(true);
  } catch (error) {
    trouble(error.message);
    if (!collection) $("reading-text").textContent = "Nothing read";
  } finally {
    over = true;
  }
  clearTimeout(timer);
  timer = setTimeout(refresh, pause());
}
const pause = () => (collection?.running_since ? DURING_A_RUN : CALM);

document.addEventListener("visibilitychange", () => {
  if (!document.hidden && Date.now() - asked >= pause()) refresh();
  else if (!document.hidden) { clearTimeout(timer); timer = setTimeout(refresh, pause() - (Date.now() - asked)); }
});
addEventListener("popstate", () => { readAddress(); if (collection) show(); });
$("to-overview").addEventListener("click", () => choose({ view: "overview" }));
$("to-files").addEventListener("click", () => choose({ view: "files" }));
$("query").addEventListener("input", (event) => choose({ query: event.target.value }, false));
$("clear").addEventListener("click", () => { choose(NO_FILTER()); $("query").focus(); });
$("facets").addEventListener("submit", (event) => event.preventDefault());
$("rows").addEventListener("click", (event) => {
  const line = event.target.closest("tr");
  if (line && !getSelection().toString()) openFile(line.dataset.name);
});
$("table").addEventListener("scroll", ({ target }) => {
  if (target.scrollTop + target.clientHeight > target.scrollHeight - 600) { drawRows($("rows").children.length + PIECE); markChosen(); }
});

function closeDetail() {
  const name = chosen.file;
  choose({ file: null });
  [...$("rows").querySelectorAll("button")].find((one) => one.dataset.key === name)?.focus();
}
$("close").addEventListener("click", closeDetail);
addEventListener("keydown", (event) => { if (event.key === "Escape" && chosen.file && event.target !== $("query")) closeDetail(); });

readAddress();
refresh();

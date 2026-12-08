// The usage dashboard: draws /api/usage (built by web/usage.rs) and redraws
// when the server says usage changed.  Every name from the data is set as
// text, never as markup.
"use strict";

const SVG = "http://www.w3.org/2000/svg";
const PERIOD_LABELS = { today: "Today", week: "Last 7 days", month: "Last 30 days", all: "All time" };
const PREVIOUS_LABELS = { today: "yesterday at this time", week: "the 7 days before", month: "the 30 days before" };
const WEEKDAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const AGENT_COLORS = { purple: "#b58cff", yellow: "#e6c35c", red: "#ff6b6b", green: "#6bd49a", blue: "#6aa8ff", gray: "#9a9aa5", orange: "#ff9f5a" };
const FALLBACK_COLORS = ["#ff7565", "#6aa8ff", "#6bd49a", "#e6c35c", "#b58cff", "#ff9f5a"];
// Redraws coalesce: a burst of usage events draws once.
const RELOAD_DEBOUNCE_MS = 400;
// Rows each ranking shows; the rest is summed in one row.
const RANKED_SHOWN = 8;
// Threads sit beside agents and models stacked: they show about as many
// rows as that stack holds, so the two columns end together.
const THREADS_SHOWN_MIN = 5;
const THREADS_SHOWN_MAX = 12;
const DAYS_SHOWN = 5;
// A model needs this share of the period's turns to be compared per turn.
const MODEL_TURNS_SHARE_MIN = 0.05;

const state = { data: null, period: "week", metric: "tokens" };
const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- format

function tokens(n) {
  const abs = Math.abs(n);
  if (abs >= 1e9) return trim(n / 1e9, abs >= 1e11 ? 0 : abs >= 1e10 ? 1 : 2) + "B";
  if (abs >= 1e6) return trim(n / 1e6, abs >= 1e8 ? 0 : 1) + "M";
  if (abs >= 1e3) return trim(n / 1e3, abs >= 1e5 ? 0 : 1) + "k";
  return String(Math.round(n));
}
function trim(x, digits) { return x.toFixed(digits).replace(/\.0+$/, "").replace(/(\.\d*[1-9])0+$/, "$1"); }
function money(n) {
  if (n >= 1000) return "$" + Math.round(n).toLocaleString("en-US");
  if (n >= 100) return "$" + n.toFixed(0);
  if (n >= 1) return "$" + n.toFixed(2);
  return n > 0 ? "$" + n.toFixed(3) : "$0";
}
function measure(t) { return state.metric === "cost" ? t.cost : t.tokens; }
function shown(t) { return state.metric === "cost" ? money(t.cost) : tokens(t.tokens); }
function pct(part, whole) { return whole > 0 ? Math.round((part / whole) * 100) : 0; }
// A share for a legend: a sliver reads as "<1%", never "0%".
function share(part, whole) { const p = pct(part, whole); return part > 0 && p === 0 ? "<1%" : `${p}%`; }
function perTurn(t) { return t.turns > 0 ? money(t.cost / t.turns) : "–"; }
function cached(t) { const sent = t.input + t.cache_read + t.cache_write; return pct(t.cache_read, sent); }
function hourLabel(h) { return String(h % 24).padStart(2, "0") + ":00"; }
function dayLabel(date) { return date.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" }); }
function shortDay(date) { return date.toLocaleDateString(undefined, { month: "short", day: "numeric" }); }

function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}
function svg(tag, attrs) {
  const node = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs || {})) node.setAttribute(k, v);
  return node;
}

// ---------------------------------------------------------------- dots

// btop's bands: a dot's colour comes from how far it is from the axis.
function band(distance, rows) {
  if (distance * 3 >= rows * 2) return "var(--dot-high)";
  if (distance * 3 >= rows) return "var(--dot-mid)";
  return "var(--dot-low)";
}

// `series` squeezed or stretched to `columns`, keeping each span's peak so a
// short burst stays visible; levels are dots lit, 0..rows.
function levels(series, columns, rows, peak) {
  const out = new Array(columns).fill(0);
  if (!series.length || peak <= 0) return out;
  for (let x = 0; x < columns; x++) {
    const start = Math.floor((x * series.length) / columns);
    const end = Math.max(start + 1, Math.ceil(((x + 1) * series.length) / columns));
    let value = 0;
    for (let i = start; i < end && i < series.length; i++) value = Math.max(value, series[i]);
    out[x] = value > 0 ? Math.max(1, Math.min(rows, Math.ceil((value * rows) / peak))) : 0;
  }
  return out;
}

// A mirrored dotted chart: `up` above the axis, `down` below.
function drawFlow(node, up, down) {
  node.replaceChildren();
  const width = Math.max(node.clientWidth, 200);
  const narrow = width < 520;
  const pitch = narrow ? 6 : 7;
  const rows = narrow ? 7 : 9;
  const radius = pitch * 0.3;
  const columns = Math.floor(width / pitch);
  const gap = pitch * 1.4;
  const height = rows * 2 * pitch + gap;
  const upPeak = Math.max(0, ...up);
  const downPeak = Math.max(0, ...down);
  const upLevels = levels(up, columns, rows, upPeak);
  const downLevels = levels(down, columns, rows, downPeak);
  const chart = svg("svg", { viewBox: `0 0 ${columns * pitch} ${height}`, height, preserveAspectRatio: "none" });
  const mid = rows * pitch + gap / 2;
  for (let x = 0; x < columns; x++) {
    const cx = x * pitch + pitch / 2;
    for (let r = 0; r < rows; r++) {
      const lit = r < upLevels[x];
      chart.append(svg("circle", { cx, cy: mid - gap / 2 - r * pitch - pitch / 2, r: lit ? radius : radius * 0.55, fill: lit ? band(r, rows) : "var(--dot-off)" }));
      const litDown = r < downLevels[x];
      chart.append(svg("circle", { cx, cy: mid + gap / 2 + r * pitch + pitch / 2, r: litDown ? radius : radius * 0.55, fill: litDown ? band(r, rows) : "var(--dot-off)" }));
    }
  }
  const hair = svg("line", { class: "hair", x1: 0, x2: 0, y1: 0, y2: height, visibility: "hidden" });
  chart.append(hair);
  node.append(chart);
  return { columns, pitch, hair };
}

// One upward dotted bar per value, `wide` dots across each.
function drawColumns(node, values, highlight) {
  node.replaceChildren();
  const width = Math.max(node.clientWidth, 200);
  const rows = width < 360 ? 9 : 13;
  const slot = width / values.length;
  const pitch = Math.max(4, Math.min(7, slot / 2));
  const radius = pitch * 0.3;
  const wide = Math.max(1, Math.floor((slot - pitch * 0.6) / pitch));
  const peak = Math.max(0, ...values);
  const height = rows * pitch;
  const chart = svg("svg", { viewBox: `0 0 ${width} ${height}`, height });
  values.forEach((value, i) => {
    const lit = value > 0 && peak > 0 ? Math.max(1, Math.ceil((value * rows) / peak)) : 0;
    const left = i * slot + (slot - wide * pitch) / 2;
    for (let c = 0; c < wide; c++) {
      for (let r = 0; r < rows; r++) {
        const on = r < lit;
        const fill = on ? (i === highlight && r === lit - 1 ? "var(--accent)" : band(r, rows)) : "var(--dot-off)";
        chart.append(svg("circle", { cx: left + c * pitch + pitch / 2, cy: height - r * pitch - pitch / 2, r: on ? radius : radius * 0.55, fill }));
      }
    }
  });
  node.append(chart);
}

// A dotted bar: `share` of the row's dots lit, coloured by how far it reaches.
function dotBar(share) {
  const bar = el("div", "bar");
  const fill = el("div", "fill " + (share > 0.66 ? "high" : share > 0.33 ? "mid" : "low"));
  fill.style.width = `${Math.max(0, Math.min(1, share)) * 100}%`;
  bar.append(fill);
  return bar;
}

// `claude-opus-5-5` reads as "Claude Opus 5.5", `openai/gpt-6.1-sol` as "GPT-6.1 Sol".
function modelName(raw) {
  if (!raw || raw === "unknown model") return "Unknown model";
  let name = raw.includes("/") ? raw.slice(raw.lastIndexOf("/") + 1) : raw;
  name = name.replace(/-\d{8}$/, "").replace(/\[.*\]$/, "");
  const claude = name.match(/^claude-([a-z]+)-(\d+)(?:-(\d+))?$/);
  if (claude) return `Claude ${cap(claude[1])} ${claude[2]}${claude[3] ? "." + claude[3] : ""}`;
  const gpt = name.match(/^gpt-([\d.]+)(?:-(.*))?$/);
  if (gpt) return `GPT-${gpt[1]}${gpt[2] ? " " + gpt[2].split("-").map(cap).join(" ") : ""}`;
  return name.split("-").map((w) => (/^\d/.test(w) ? w : cap(w))).join(" ");
}
function cap(word) { return word.charAt(0).toUpperCase() + word.slice(1); }

// ---------------------------------------------------------------- sections

function hero(p) {
  $("hero-label").textContent = PERIOD_LABELS[p.key] + (p.key === "all" && state.data.first ? " · since " + shortDay(new Date(state.data.first * 1000)) : "");
  const t = p.totals;
  if (state.metric === "cost") {
    $("hero-value").textContent = money(t.cost);
    $("hero-unit").textContent = "estimated";
    $("hero-meta").textContent = `${tokens(t.tokens)} tokens · ${t.turns.toLocaleString()} turns · ${perTurn(t)} a turn`;
  } else {
    $("hero-value").textContent = tokens(t.tokens);
    $("hero-unit").textContent = "tokens";
    $("hero-meta").textContent = `${money(t.cost)} estimated · ${t.turns.toLocaleString()} turns · ${cached(t)}% from cache`;
  }
  const delta = $("hero-delta");
  const before = p.previous ? measure(p.previous) : 0;
  if (p.previous && before > 0) {
    const change = Math.round(((measure(t) - before) / before) * 100);
    delta.hidden = false;
    delta.className = "delta " + (change > 0 ? "up" : "down");
    delta.textContent = `${change > 0 ? "↑" : change < 0 ? "↓" : "="} ${Math.abs(change)}% vs ${PREVIOUS_LABELS[p.key]}`;
  } else {
    delta.hidden = true;
  }
  const average = state.metric === "cost" ? money(p.average.cost) : tokens(p.average.tokens);
  $("hero-average").textContent = p.days > 1 ? `Daily average ${average}` : "";
  flow(p);
}

function bucketName(secs) {
  if (secs === 3600) return "hour";
  if (secs < 86400) return `${secs / 3600} h`;
  if (secs === 86400) return "day";
  return `${secs / 86400} days`;
}

function flow(p) {
  const s = p.series;
  const node = $("flow");
  const drawn = drawFlow(node, s.sent, s.received);
  const per = bucketName(s.bucket_secs);
  $("sent-peak").textContent = `peak ${tokens(Math.max(0, ...s.sent))}/${per}`;
  $("received-peak").textContent = `peak ${tokens(Math.max(0, ...s.received))}/${per}`;
  axis(p);
  const scrub = $("scrub");
  const at = (event) => {
    const box = node.getBoundingClientRect();
    const x = Math.min(Math.max(event.clientX - box.left, 0), box.width - 1);
    const column = Math.floor((x / box.width) * drawn.columns);
    const index = Math.min(s.sent.length - 1, Math.floor((column * s.sent.length) / drawn.columns));
    const when = new Date((s.start + index * s.bucket_secs) * 1000);
    const label = s.bucket_secs < 86400
      ? (p.key === "today" ? "" : when.toLocaleDateString(undefined, { weekday: "short" }) + " ") + hourLabel(when.getHours())
      : shortDay(when);
    scrub.textContent = `${label} · sent ${tokens(s.sent[index])} · written ${tokens(s.received[index])}`;
    const cx = column * drawn.pitch + drawn.pitch / 2;
    drawn.hair.setAttribute("x1", cx);
    drawn.hair.setAttribute("x2", cx);
    drawn.hair.setAttribute("visibility", "visible");
  };
  node.onpointermove = at;
  node.onpointerdown = at;
  node.onpointerleave = () => { scrub.textContent = ""; drawn.hair.setAttribute("visibility", "hidden"); };
}

// Labels where days (or, today, hours) begin, placed where they fall.
function axis(p) {
  const s = p.series;
  const span = s.sent.length * s.bucket_secs;
  const marks = [];
  if (p.key === "today") {
    for (const h of [0, 6, 12, 18]) marks.push([h * 3600, hourLabel(h)]);
  } else {
    const days = Math.round(span / 86400);
    const every = days <= 7 ? 1 : days <= 31 ? (window.innerWidth < 520 ? 7 : 5) : Math.ceil(days / (window.innerWidth < 520 ? 4 : 7));
    for (let d = 0; d < days; d += every) {
      const when = new Date((s.start + d * 86400) * 1000);
      marks.push([d * 86400, p.key === "week" ? when.toLocaleDateString(undefined, { weekday: "short" }) : shortDay(when)]);
    }
  }
  const box = $("flow-axis");
  box.replaceChildren(...marks.map(([offset, label]) => {
    const mark = el("span", null, label);
    mark.style.left = `${(offset / span) * 100}%`;
    return mark;
  }));
}

// The group's rows by the measure picked: the first `RANKED_SHOWN`, then the
// rest (with what the server already summed) as one.
function byMeasure(group, shown) {
  const sorted = [...group.rows].sort((a, b) => measure(b.totals) - measure(a.totals));
  const rows = sorted.slice(0, shown);
  const rest = sorted.slice(shown);
  let others = group.others ? { count: group.others.count, totals: { ...group.others.totals } } : null;
  for (const row of rest) {
    others = others || { count: 0, totals: { tokens: 0, cost: 0, turns: 0, input: 0, cache_read: 0, cache_write: 0, output: 0, reasoning: 0 } };
    others.count += 1;
    for (const k of Object.keys(others.totals)) others.totals[k] += row.totals[k];
  }
  return { rows, others };
}

function shownFor(kind) {
  if (kind !== "thread") return RANKED_SHOWN;
  const p = state.data.periods[state.period];
  const beside = Math.min(RANKED_SHOWN, p.agents.rows.length) + Math.min(RANKED_SHOWN, p.models.rows.length) + 1;
  return Math.max(THREADS_SHOWN_MIN, Math.min(THREADS_SHOWN_MAX, beside));
}

function ranking(listId, group, kind) {
  const list = $(listId);
  list.replaceChildren();
  group = byMeasure(group, shownFor(kind));
  const rows = group.rows;
  if (!rows.length) { list.append(el("li", "empty", "Nothing yet in this period.")); return; }
  const top = Math.max(...rows.map((r) => measure(r.totals)), 1e-9);
  rows.forEach((row, i) => {
    const t = row.totals;
    const item = el("li", "row");
    if (kind === "agent") {
      const avatar = el("span", "avatar", (row.name || "?").slice(0, 1).toUpperCase());
      avatar.style.background = AGENT_COLORS[row.color] || FALLBACK_COLORS[i % FALLBACK_COLORS.length];
      item.append(avatar);
    } else {
      item.append(el("span", "rank-no", String(i + 1)));
    }
    const who = el("div", "who");
    who.append(el("span", "name", kind === "model" ? modelName(row.name) : row.name));
    const meta = kind === "thread"
      ? `${t.turns.toLocaleString()} turns · ${state.metric === "cost" ? tokens(t.tokens) + " tokens" : money(t.cost)}`
      : t.turns > 0 ? `${t.turns.toLocaleString()} turns · ${perTurn(t)} a turn · ${cached(t)}% cached` : `no turns recorded · ${cached(t)}% cached`;
    who.append(el("span", "meta", meta));
    item.append(who);
    item.append(el("span", "value", shown(t)));
    item.append(dotBar(measure(t) / top));
    list.append(item);
  });
  if (group.others) {
    const item = el("li", "row others");
    item.append(el("span", "rank-no", "…"));
    const who = el("div", "who");
    who.append(el("span", "name", `${group.others.count} more`));
    item.append(who);
    item.append(el("span", "value", shown(group.others.totals)));
    list.append(item);
  }
}

function hours(p) {
  const values = p.hours;
  const total = values.reduce((a, b) => a + b, 0);
  let peak = 0;
  values.forEach((v, h) => { if (v > values[peak]) peak = h; });
  drawColumns($("hours"), values, total > 0 ? peak : -1);
  $("hours-note").textContent = total > 0 ? `Busiest at ${hourLabel(peak)} · ${pct(values[peak], total)}% of the period's tokens in that hour` : "No usage in this period yet.";
  const week = $("week");
  week.replaceChildren();
  const max = Math.max(1, ...p.week.flat());
  p.week.forEach((dayValues, d) => {
    week.append(el("span", "day", WEEKDAYS[d]));
    const width = 24 * 10;
    const line = svg("svg", { viewBox: `0 0 ${width} 10`, preserveAspectRatio: "xMinYMid meet" });
    dayValues.forEach((v, h) => {
      const share = v / max;
      const on = v > 0;
      line.append(svg("circle", { cx: h * 10 + 5, cy: 5, r: on ? 1.6 + Math.sqrt(share) * 2.6 : 1, fill: on ? band(Math.min(8, Math.floor(share * 9)), 9) : "var(--dot-off)" }));
    });
    week.append(line);
  });
}

// How the week is spread: weekdays against the weekend, and the busiest day.
function weekNote(p) {
  const perDay = p.week.map((d) => d.reduce((a, b) => a + b, 0));
  const total = perDay.reduce((a, b) => a + b, 0);
  if (total === 0) { $("week-note").textContent = "No usage in this period yet."; return; }
  const busiest = perDay.indexOf(Math.max(...perDay));
  const weekend = pct(perDay[5] + perDay[6], total);
  $("week-note").textContent = `${weekend}% on weekends · ${["Mondays", "Tuesdays", "Wednesdays", "Thursdays", "Fridays", "Saturdays", "Sundays"][busiest]} are your busiest`;
}

function averages(p) {
  const t = p.totals;
  const active = Math.max(1, p.active_days);
  const stats = [
    ["Tokens per turn", t.turns > 0 ? tokens(t.tokens / t.turns) : "–"],
    ["Cost per turn", t.turns > 0 ? money(t.cost / t.turns) : "–"],
    ["Turns per working day", p.active_days > 0 ? String(Math.round(t.turns / active)) : "–"],
    ["Days you worked", `${p.active_days} of ${p.days}`],
  ];
  const box = $("averages");
  box.replaceChildren(...stats.map(([label, value]) => {
    const item = el("div");
    item.append(el("dt", null, label), el("dd", null, value));
    return item;
  }));
}

function days(p) {
  const list = $("days");
  list.replaceChildren();
  if (!p.top_days.length) { list.append(el("li", "empty", "Nothing yet in this period.")); return; }
  const shownDays = [...p.top_days].sort((a, b) => measure(b.totals) - measure(a.totals)).slice(0, DAYS_SHOWN);
  const top = Math.max(...shownDays.map((d) => measure(d.totals)), 1e-9);
  shownDays.forEach((d, i) => {
    const item = el("li", "row");
    item.append(el("span", "rank-no", String(i + 1)));
    const who = el("div", "who");
    who.append(el("span", "name", dayLabel(new Date(d.date + "T12:00:00"))));
    const average = state.metric === "cost" ? p.average.cost : p.average.tokens;
    const ratio = average > 0 ? measure(d.totals) / average : 0;
    who.append(el("span", "meta", `${d.totals.turns.toLocaleString()} turns${ratio >= 1.5 ? ` · ${ratio.toFixed(1)}× your daily average` : ""}`));
    item.append(who);
    item.append(el("span", "value", shown(d.totals)));
    item.append(dotBar(measure(d.totals) / top));
    list.append(item);
  });
}

function kinds(p) {
  const t = p.totals;
  const parts = [
    ["k-cache-read", "Read from cache", t.cache_read],
    ["k-input", "Sent fresh", t.input],
    ["k-cache-write", "Written to cache", t.cache_write],
    ["k-output", "Written by agents", t.output],
  ];
  const total = parts.reduce((a, p2) => a + p2[2], 0);
  const bar = $("kinds-bar");
  bar.replaceChildren();
  const legend = $("kinds");
  legend.replaceChildren();
  for (const [cls, label, value] of parts) {
    if (total > 0 && value > 0) {
      const seg = el("span", cls);
      seg.style.flex = String(value / total);
      bar.append(seg);
    }
    const item = el("li");
    item.append(el("span", "swatch " + cls), el("span", null, label), el("span", "pct", total > 0 ? `${tokens(value)} · ${share(value, total)}` : "–"));
    legend.append(item);
  }
  if (t.reasoning > 0) {
    const item = el("li");
    item.append(el("span", "swatch k-reasoning"), el("span", null, "Thinking, within written"), el("span", "pct", `${tokens(t.reasoning)} · ${share(t.reasoning, t.output)} of written`));
    legend.append(item);
  }
}

// ---------------------------------------------------------------- insights

// A few plain sentences about the period, the most telling first.
function insights(p) {
  const t = p.totals;
  const out = [];
  if (t.tokens === 0) {
    out.push(["Quiet", "Nothing spent in this period yet", "When your agents work, what they spend shows up here as it happens."]);
    return out;
  }
  const sent = t.input + t.cache_read + t.cache_write;
  if (sent > 0) {
    const share = pct(t.cache_read, sent);
    out.push(share >= 70
      ? ["Cache", `${share}% of what agents send comes from cache`, "Cached context costs about a tenth of fresh input. Long-lived sessions keep it warm; starting a new thread for a small follow-up throws it away."]
      : ["Cache", `Only ${share}% of context is cached`, "Each fresh start resends the whole context at full price. Keeping work in one thread, and resuming rather than restarting, makes the cache do more."]);
  }
  if (t.output > 0) {
    const ratio = sent / t.output;
    if (ratio >= 20) {
      out.push(["Context", `Agents read ${Math.round(ratio)} tokens for every one they write`, "Most of the spend is context, not answers. Splitting big threads, trimming tools and compacting long sessions brings this down."]);
    }
  }
  const turnsAll = p.models.rows.reduce((a, m) => a + m.totals.turns, 0);
  const models = p.models.rows.filter((m) => m.totals.turns >= turnsAll * MODEL_TURNS_SHARE_MIN && m.totals.cost > 0);
  if (models.length >= 2) {
    const byTurn = [...models].sort((a, b) => b.totals.cost / b.totals.turns - a.totals.cost / a.totals.turns);
    const dear = byTurn[0];
    const cheap = byTurn[byTurn.length - 1];
    const times = (dear.totals.cost / dear.totals.turns) / (cheap.totals.cost / cheap.totals.turns);
    if (times >= 1.5) {
      out.push(["Models", `${modelName(dear.name)} costs ${times.toFixed(1)}× ${modelName(cheap.name)} per turn`,
        `${perTurn(dear.totals)} against ${perTurn(cheap.totals)} a turn. It took ${pct(dear.totals.cost, t.cost)}% of the spend for ${pct(dear.totals.turns, turnsAll)}% of the turns: quick fixes and reviews may not need it.`]);
    }
  }
  const total = p.hours.reduce((a, b) => a + b, 0);
  if (total > 0) {
    let best = 0;
    let bestSum = -1;
    for (let h = 0; h < 24; h++) {
      const sum = p.hours[h] + p.hours[(h + 1) % 24] + p.hours[(h + 2) % 24];
      if (sum > bestSum) { bestSum = sum; best = h; }
    }
    const share = pct(bestSum, total);
    const night = best >= 20 || best <= 2;
    out.push(["Rhythm", `${night ? "A night owl: " : ""}your busiest stretch is ${hourLabel(best)} to ${hourLabel(best + 3)}`,
      `${share}% of the period's tokens landed in those three hours. If you're on a plan with a 5-hour limit, that's where it runs out first.`]);
  }
  const thread = p.threads.rows[0];
  if (thread && pct(measure(thread.totals), measure(t)) >= 15) {
    out.push(["Threads", `One thread took ${pct(measure(thread.totals), measure(t))}% of it all`,
      `"${thread.name}": ${thread.totals.turns.toLocaleString()} turns, ${money(thread.totals.cost)}. Big threads drag their whole context into every turn.`]);
  }
  const day = [...p.top_days].sort((a, b) => b.totals.tokens - a.totals.tokens)[0];
  if (day && p.days > 1 && p.average.tokens > 0) {
    const ratio = day.totals.tokens / p.average.tokens;
    if (ratio >= 1.8) {
      out.push(["Days", `${dayLabel(new Date(day.date + "T12:00:00"))} was ${ratio.toFixed(1)}× a usual day`,
        `${tokens(day.totals.tokens)} tokens and ${money(day.totals.cost)} in one day.`]);
    }
  }
  return out.slice(0, 4);
}

function drawInsights(p) {
  const box = $("insights");
  box.replaceChildren();
  for (const [kicker, headline, body] of insights(p)) {
    const card = el("article", "insight");
    card.append(el("span", "kicker", kicker), el("p", "headline", headline), el("p", "body", body));
    box.append(card);
  }
}

// ---------------------------------------------------------------- page

function subtitle() {
  const all = state.data.periods.all;
  const agents = all.agents.rows.length + (all.agents.others ? all.agents.others.count : 0);
  const threads = all.threads.rows.length + (all.threads.others ? all.threads.others.count : 0);
  const since = state.data.first ? ` since ${shortDay(new Date(state.data.first * 1000))}` : "";
  $("subtitle").textContent = agents > 0 ? `${agents} agents · ${threads} threads${since}` : "No usage recorded yet";
}

function render() {
  if (!state.data || !state.data.periods) return;
  const p = state.data.periods[state.period];
  for (const b of document.querySelectorAll("[data-period]")) b.setAttribute("aria-selected", String(b.dataset.period === state.period));
  for (const b of document.querySelectorAll("[data-metric]")) b.setAttribute("aria-selected", String(b.dataset.metric === state.metric));
  subtitle();
  hero(p);
  drawInsights(p);
  ranking("agents", p.agents, "agent");
  ranking("models", p.models, "model");
  ranking("threads", p.threads, "thread");
  hours(p);
  weekNote(p);
  days(p);
  averages(p);
  kinds(p);
  $("updated").textContent = "Live · updated " + new Date().toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

async function load() {
  try {
    const response = await fetch("/api/usage", { cache: "no-store" });
    if (!response.ok) throw new Error(`the server answered ${response.status}`);
    const data = await response.json();
    if (data.error) throw new Error(data.error);
    state.data = data;
    render();
  } catch (error) {
    $("subtitle").textContent = "Couldn't read usage: " + error.message;
  }
}

function listen() {
  let timer = null;
  const events = new EventSource("/api/events");
  events.onmessage = () => {
    clearTimeout(timer);
    timer = setTimeout(load, RELOAD_DEBOUNCE_MS);
  };
}

for (const b of document.querySelectorAll("[data-period]")) b.addEventListener("click", () => { state.period = b.dataset.period; render(); });
for (const b of document.querySelectorAll("[data-metric]")) b.addEventListener("click", () => { state.metric = b.dataset.metric; render(); });
let resizeTimer = null;
window.addEventListener("resize", () => { clearTimeout(resizeTimer); resizeTimer = setTimeout(render, 120); });
load();
listen();

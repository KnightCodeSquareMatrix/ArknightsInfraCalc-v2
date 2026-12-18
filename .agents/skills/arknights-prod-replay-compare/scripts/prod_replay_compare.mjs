#!/usr/bin/env node
import fs from "fs";
import path from "path";
import net from "net";
import crypto from "crypto";
import { spawn } from "child_process";
import { fileURLToPath } from "url";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_RUNS_DIRS = ["/var/lib/arknights-infra/cli-runs"];
const DEFAULT_BEFORE_BIN = "/opt/arknights-infra/shared/bin/infra-cli";
const DEFAULT_BEFORE_DATA = "/opt/arknights-infra/shared/bin-data";
const CORE_FOCUS_OPS = [
  "迷迭香", "黑键", "爱丽丝", "车尔尼", "塑心",
  "巫恋", "龙舌兰", "但书", "可露希尔", "菲亚梅塔", "琴柳",
];
const ALL_FACILITIES = [
  "trade_post", "factory", "power_plant",
  "control_center", "office", "meeting_room", "dormitory",
];
const DETAIL_FACILITIES = new Set([
  "trade_post", "factory", "control_center", "office", "meeting_room",
]);
const ALLOWED_METHODS = new Set(["http.jobs", "http.solve", "plan.compute"]);

function printUsage() {
  console.log(`Usage: node prod_replay_compare.mjs [options]
  --work-dir <dir>       Working directory (default: script directory)
  --runs-dir <dir>       cli-runs directory, repeatable (default: ${DEFAULT_RUNS_DIRS[0]})
  --before-bin <path>    Baseline infra-cli path (default: ${DEFAULT_BEFORE_BIN})
  --before-data <dir>    Baseline data dir (default: ${DEFAULT_BEFORE_DATA})
  --after-bin <path>     Candidate infra-cli path (default: <work-dir>/infra-cli-after)
  --after-data <dir>     Candidate data dir (default: <work-dir>/data-after)
  --limit <N>            Max unique cases to test (default: 1000)
  --concurrency <C>      HTTP request concurrency (default: 4)
  --focus-ops <ops>      Comma-separated extra focus operators merged with core list
  --report-out <path>    Output report path (default: <work-dir>/report.json)
  -h, --help             Show this help message`);
}

function parsePositiveInt(raw, flagName) {
  const num = Number(raw);
  if (!Number.isInteger(num) || num <= 0) {
    throw new Error(`Invalid positive integer for ${flagName}: ${raw}`);
  }
  return num;
}

function parseArgs(argv) {
  let workDir = SCRIPT_DIR;
  const runsDirs = [];
  let beforeBin = DEFAULT_BEFORE_BIN;
  let beforeData = DEFAULT_BEFORE_DATA;
  let afterBin = null;
  let afterData = null;
  let limit = 1000;
  let concurrency = 4;
  let reportOut = null;
  const extraFocusOps = [];

  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];
    if (token === "-h" || token === "--help") {
      printUsage();
      process.exit(0);
    }
    const eqIdx = token.indexOf("=");
    const flag = eqIdx >= 0 ? token.slice(0, eqIdx) : token;
    const takeVal = () => {
      if (eqIdx >= 0) return token.slice(eqIdx + 1);
      if (i + 1 >= argv.length) throw new Error(`Missing value for ${flag}`);
      return argv[++i];
    };
    if (flag === "--work-dir") workDir = path.resolve(takeVal());
    else if (flag === "--runs-dir") runsDirs.push(takeVal());
    else if (flag === "--before-bin") beforeBin = takeVal();
    else if (flag === "--before-data") beforeData = takeVal();
    else if (flag === "--after-bin") afterBin = takeVal();
    else if (flag === "--after-data") afterData = takeVal();
    else if (flag === "--limit") limit = parsePositiveInt(takeVal(), "--limit");
    else if (flag === "--concurrency") concurrency = parsePositiveInt(takeVal(), "--concurrency");
    else if (flag === "--report-out") reportOut = takeVal();
    else if (flag === "--focus-ops") {
      for (const item of takeVal().split(",")) {
        const op = item.trim();
        if (op) extraFocusOps.push(op);
      }
    } else {
      throw new Error(`Unknown option: ${token}`);
    }
  }

  return {
    workDir,
    runsDirs: runsDirs.length > 0 ? runsDirs : [...DEFAULT_RUNS_DIRS],
    beforeBin,
    beforeData,
    afterBin: afterBin || path.join(workDir, "infra-cli-after"),
    afterData: afterData || path.join(workDir, "data-after"),
    limit,
    concurrency,
    focusOps: [...new Set([...CORE_FOCUS_OPS, ...extraFocusOps])],
    reportOut: reportOut || path.join(workDir, "report.json"),
  };
}

function canonicalize(v) {
  if (Array.isArray(v)) return v.map(canonicalize);
  if (v && typeof v === "object") {
    const out = {};
    for (const k of Object.keys(v).sort()) out[k] = canonicalize(v[k]);
    return out;
  }
  return v;
}

function layoutShape(layout) {
  let t = 0, m = 0, p = 0;
  for (const r of layout?.rooms || []) {
    const k = r.facility || r.kind;
    if (k === "trade_post" || k === "trade") t++;
    else if (k === "factory" || k === "manufacture") m++;
    else if (k === "power_plant" || k === "power") p++;
  }
  return `${t}${m}${p}`;
}

function loadUniqueCases(runsDirs, limit) {
  const entries = [];
  for (const root of runsDirs) {
    if (!fs.existsSync(root)) continue;
    for (const dirName of fs.readdirSync(root)) {
      entries.push({ dirName, reqPath: path.join(root, dirName, "serve-request.jsonl") });
    }
  }
  entries.sort((a, b) => (a.dirName < b.dirName ? 1 : a.dirName > b.dirName ? -1 : 0));
  const seen = new Set();
  const cases = [];
  let scanned = 0, validPlan = 0;
  for (const { dirName, reqPath } of entries) {
    if (cases.length >= limit) break;
    if (!fs.existsSync(reqPath)) continue;
    scanned++;
    try {
      const firstLine = fs.readFileSync(reqPath, "utf8").split(/\r?\n/)[0];
      if (!firstLine) continue;
      const obj = JSON.parse(firstLine);
      if (!ALLOWED_METHODS.has(obj.method)) continue;
      const params = obj.params || {};
      if (!params.layout || !Array.isArray(params.operbox) || params.operbox.length === 0) continue;
      validPlan++;
      const canon = JSON.stringify(canonicalize({
        layout: params.layout,
        operbox: params.operbox,
        options: params.options || {},
      }));
      const hash = crypto.createHash("sha256").update(canon).digest("hex");
      if (seen.has(hash)) continue;
      seen.add(hash);
      cases.push({
        idx: cases.length,
        dirName,
        id: dirName.split("_").pop(),
        reqPath,
        shape: layoutShape(params.layout),
      });
    } catch {}
  }
  return { cases, scanned, validPlan, uniqueFound: seen.size };
}

function readSolveParams(reqPath) {
  const line = fs.readFileSync(reqPath, "utf8").split(/\r?\n/)[0];
  return JSON.parse(line).params;
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });
}

async function startServer(binPath, dataDir) {
  const port = await getFreePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  let stderrBytes = 0;
  const proc = spawn("nice", [
    "-n", "15", binPath, "http-serve",
    "--bind", `127.0.0.1:${port}`,
    "--data-dir", dataDir,
    "--slow-concurrency", "4",
    "--slow-threads", "4",
    "--fast-concurrency", "4",
  ], { stdio: ["ignore", "pipe", "pipe"] });
  proc.stderr.on("data", (c) => { stderrBytes += c.length; });
  const deadline = Date.now() + 30000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) throw new Error(`${binPath} exited early: ${proc.exitCode}`);
    try {
      const r = await fetch(`${baseUrl}/healthz`);
      if (r.ok) return { baseUrl, proc, getStderrBytes: () => stderrBytes };
    } catch {}
    await new Promise((r) => setTimeout(r, 200));
  }
  try { proc.kill("SIGKILL"); } catch {}
  throw new Error(`healthz timeout for ${binPath}`);
}

async function stopServer(srv) {
  if (!srv || !srv.proc) return;
  if (srv.proc.exitCode !== null) return;
  srv.proc.kill("SIGTERM");
  await Promise.race([
    new Promise((r) => srv.proc.once("exit", r)),
    new Promise((r) => setTimeout(() => { try { srv.proc.kill("SIGKILL"); } catch {} r(); }, 5000)),
  ]);
}

function computeSavedGold(sched) {
  let th = 0, sg = 0;
  for (const sh of sched?.shifts || []) {
    const h = sh.duration_hours || 0;
    th += h;
    let roomGold = 0;
    for (const r of sh.rooms || []) {
      roomGold += (r.efficiency?.gold_equivalent_efficiency || 0) * 10000;
    }
    sg += h * roomGold;
  }
  return th > 0 ? sg / th : 0;
}

function computeKbVal(sched) {
  const prod = sched?.daily?.production || {};
  const savedGold = computeSavedGold(sched);
  const val = 0.5 * (prod.lmd || 0)
    + 0.8 * ((prod.pure_gold || 0) + savedGold)
    + (prod.battle_records || 0)
    + 33.33 * (prod.orundum || 0)
    + 333.33 * (prod.originium_shards || 0);
  return {
    saved_gold: Number(savedGold.toFixed(1)),
    kb_val: Number(val.toFixed(1)),
  };
}
function extractDomainTrace(sched, focusSet) {
  const focusFacilities = {};
  let maxOfficeSpd = null, maxMeetingSpd = null;
  const shiftSig = (sched?.shifts || []).map((sh) => {
    const byFac = Object.fromEntries(ALL_FACILITIES.map((f) => [f, []]));
    for (const r of sh.rooms || []) {
      const ops = (r.slots || []).map((s) => s.operator).filter(Boolean);
      for (const op of ops) {
        if (focusSet.has(op)) {
          if (!focusFacilities[op]) focusFacilities[op] = new Set();
          focusFacilities[op].add(r.facility);
        }
      }
      const spd = r.efficiency?.support_speed_bonus_pct ?? null;
      if (r.facility === "office" && spd !== null) {
        maxOfficeSpd = maxOfficeSpd === null ? spd : Math.max(maxOfficeSpd, spd);
      }
      if (r.facility === "meeting_room" && spd !== null) {
        maxMeetingSpd = maxMeetingSpd === null ? spd : Math.max(maxMeetingSpd, spd);
      }
      if (byFac[r.facility]) {
        byFac[r.facility].push({ id: r.room_id, ops, spd });
      }
    }
    return byFac;
  });
  const focusOut = {};
  for (const [k, s] of Object.entries(focusFacilities)) focusOut[k] = [...s].sort();
  return { shiftSig, focusOut, maxOfficeSpd, maxMeetingSpd };
}

function extractSummary(sched, elapsedMs, status, error, focusSet) {
  if (!sched) return { status, ok: false, elapsed_ms: elapsedMs, error };
  const daily = sched.daily || {};
  const prod = daily.production || {};
  const kb = computeKbVal(sched);
  const trace = extractDomainTrace(sched, focusSet);
  return {
    status,
    ok: true,
    elapsed_ms: elapsedMs,
    rotation_mode: sched.rotation_mode || null,
    profile_key: sched.profile_key || null,
    trade: Number((daily.trade || 0).toFixed(3)),
    manufacture: Number((daily.manufacture || 0).toFixed(3)),
    power: Number((daily.power || 0).toFixed(3)),
    total: Number(((daily.trade || 0) + (daily.manufacture || 0)).toFixed(3)),
    lmd: Number((prod.lmd || 0).toFixed(2)),
    pure_gold: Number((prod.pure_gold || 0).toFixed(2)),
    battle_records: Number((prod.battle_records || 0).toFixed(2)),
    saved_gold: kb.saved_gold,
    kb_val: kb.kb_val,
    trace,
  };
}

function trimSched(sched) {
  return {
    rotation_mode: sched.rotation_mode,
    profile_key: sched.profile_key,
    daily: sched.daily,
    shifts: sched.shifts || [],
  };
}

function buildManualEvalReq(params, sched) {
  const extSet = new Set();
  const shifts = (sched.shifts || []).map((sh) => {
    const rooms = (sh.rooms || []).map((r) => {
      for (const s of r.slots || []) {
        if (s.is_external && s.operator) extSet.add(s.operator);
      }
      const rm = { room_id: r.room_id, facility: r.facility, level: r.level, slots: r.slots || [] };
      if (r.product !== undefined && r.product !== null) rm.product = r.product;
      return rm;
    });
    const out = { duration_hours: sh.duration_hours, rooms };
    if (sh.events?.fiammetta_target) out.fiammetta_target = sh.events.fiammetta_target;
    if (sh.events?.drone_target_room_id) out.drone_target_room_id = sh.events.drone_target_room_id;
    if (sh.events?.training_assist) out.training_assist = sh.events.training_assist;
    if (sh.events?.empty_recycle) out.empty_recycle = true;
    return out;
  });
  return {
    contract_version: 2,
    mode: "schedule",
    layout: params.layout,
    operbox: params.operbox,
    fiammetta_enabled: params.options?.fiammetta_enabled ?? true,
    external_operator_names: [...extSet],
    shifts,
  };
}

function inspectShifts(sched) {
  const shifts = (sched?.shifts || []).map((sh, i) => {
    const rooms = (sh.rooms || [])
      .filter((r) => DETAIL_FACILITIES.has(r.facility))
      .map((r) => ({
        room_id: r.room_id,
        facility: r.facility,
        ops: (r.slots || []).map((s) => s.operator).filter(Boolean),
        skill: r.efficiency?.skill_efficiency ?? null,
        fin: r.efficiency?.final_efficiency ?? null,
        spd: r.efficiency?.support_speed_bonus_pct ?? null,
      }));
    return { idx: i, hrs: sh.duration_hours, fiam: sh.events?.fiammetta_target || null, rooms };
  });
  return { shifts };
}

async function runPool(items, concurrency, fn) {
  let cursor = 0;
  const results = new Array(items.length);
  async function worker() {
    while (true) {
      const i = cursor++;
      if (i >= items.length) break;
      results[i] = await fn(items[i], i);
    }
  }
  await Promise.all(Array.from({ length: concurrency }, worker));
  return results;
}

async function postJson(url, payload, timeoutMs) {
  const resp = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(payload),
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await resp.text();
  let body = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    body = text;
  }
  return { status: resp.status, body };
}

async function runSolvePass(name, binPath, dataDir, cases, concurrency, saveDir, focusSet, filterFn) {
  fs.mkdirSync(saveDir, { recursive: true });
  const srv = await startServer(binPath, dataDir);
  const t0 = Date.now();
  let done = 0, okCnt = 0;
  const stepLog = cases.length <= 20 ? 5 : 100;
  try {
    const res = await runPool(cases, concurrency, async (c) => {
      const params = readSolveParams(c.reqPath);
      const payload = {
        contract_version: 2,
        layout: params.layout,
        operbox: params.operbox,
        labels: params.labels || {},
        options: { ...(params.options || {}), assert_invariants: true },
      };
      const reqT0 = performance.now();
      let status = 0, body = null, err = null;
      try {
        const r = await postJson(`${srv.baseUrl}/v1/solve`, payload, 90000);
        status = r.status;
        body = r.body;
      } catch (e) {
        err = String(e);
      }
      const ms = Number((performance.now() - reqT0).toFixed(1));
      const sched = status === 200 && body?.schedule ? body.schedule : null;
      const summary = extractSummary(sched, ms, status, sched ? null : (body?.error || body || err), focusSet);
      if (summary.ok) {
        okCnt++;
        if (!filterFn || filterFn(c, summary)) {
          fs.writeFileSync(path.join(saveDir, `${c.idx}.json`), JSON.stringify(trimSched(sched)));
        }
      }
      done++;
      if (done % stepLog === 0 || done === cases.length) {
        console.log(`[${name}] ${done}/${cases.length} done (ok=${okCnt}, elapsed=${((Date.now() - t0) / 1000).toFixed(1)}s)`);
      }
      return summary;
    });
    return { results: res, stderrBytes: srv.getStderrBytes(), wallSec: Number(((Date.now() - t0) / 1000).toFixed(1)) };
  } finally {
    await stopServer(srv);
  }
}

function percentiles(arr) {
  if (arr.length === 0) return {};
  const s = [...arr].sort((a, b) => a - b);
  const pick = (p) => s[Math.min(s.length - 1, Math.floor((s.length - 1) * p))];
  return { p50: pick(0.5), p95: pick(0.95), p99: pick(0.99), max: s[s.length - 1] };
}

function computeDomainDiffs(cases, beforeRes, afterRes, focusOps) {
  const changed = Object.fromEntries(ALL_FACILITIES.map((f) => [f, 0]));
  const focusStats = {};
  for (const op of focusOps) focusStats[op] = { before: 0, after: 0, gained: 0, lost: 0, facilitiesAfter: {} };
  let officeSpdUp = 0, officeSpdDown = 0, officeSpdSame = 0;
  let meetingSpdUp = 0, meetingSpdDown = 0, meetingSpdSame = 0;
  const officeSamples = [], meetingSamples = [], focusDiffSamples = [];

  for (const c of cases) {
    const b = beforeRes[c.idx], a = afterRes[c.idx];
    if (!b?.ok || !a?.ok) continue;
    for (const fac of ALL_FACILITIES) {
      const bSig = JSON.stringify(b.trace.shiftSig.map((s) => s[fac]));
      const aSig = JSON.stringify(a.trace.shiftSig.map((s) => s[fac]));
      if (bSig !== aSig) changed[fac]++;
    }
    const changedOps = {};
    for (const op of focusOps) {
      const bFacs = b.trace.focusOut[op] || [];
      const aFacs = a.trace.focusOut[op] || [];
      const inB = bFacs.length > 0, inA = aFacs.length > 0;
      if (inB) focusStats[op].before++;
      if (inA) {
        focusStats[op].after++;
        for (const f of aFacs) {
          focusStats[op].facilitiesAfter[f] = (focusStats[op].facilitiesAfter[f] || 0) + 1;
        }
      }
      if (!inB && inA) focusStats[op].gained++;
      if (inB && !inA) focusStats[op].lost++;
      if (JSON.stringify(bFacs) !== JSON.stringify(aFacs)) {
        changedOps[op] = { before: bFacs, after: aFacs };
      }
    }
    if (Object.keys(changedOps).length > 0 && focusDiffSamples.length < 15) {
      focusDiffSamples.push({
        id: c.id, shape: c.shape, changedOps,
        dT: Number((a.trade - b.trade).toFixed(3)),
        dM: Number((a.manufacture - b.manufacture).toFixed(3)),
        dKB: Number((a.kb_val - b.kb_val).toFixed(1)),
      });
    }
    const bO = b.trace.maxOfficeSpd, aO = a.trace.maxOfficeSpd;
    if (bO !== null && aO !== null) {
      if (aO > bO + 1e-6) {
        officeSpdUp++;
        if (officeSamples.length < 10) {
          officeSamples.push({
            id: c.id, shape: c.shape, bSpd: bO, aSpd: aO,
            bOps: b.trace.shiftSig.map((s) => s.office.flatMap((r) => r.ops)),
            aOps: a.trace.shiftSig.map((s) => s.office.flatMap((r) => r.ops)),
          });
        }
      } else if (aO < bO - 1e-6) officeSpdDown++;
      else officeSpdSame++;
    }
    const bM = b.trace.maxMeetingSpd, aM = a.trace.maxMeetingSpd;
    if (bM !== null && aM !== null) {
      if (aM > bM + 1e-6) {
        meetingSpdUp++;
        if (meetingSamples.length < 10) {
          meetingSamples.push({
            id: c.id, shape: c.shape, bSpd: bM, aSpd: aM,
            bOps: b.trace.shiftSig.map((s) => s.meeting_room.flatMap((r) => r.ops)),
            aOps: a.trace.shiftSig.map((s) => s.meeting_room.flatMap((r) => r.ops)),
          });
        }
      } else if (aM < bM - 1e-6) meetingSpdDown++;
      else meetingSpdSame++;
    }
  }
  return {
    changed, focusStats,
    officeSpdUp, officeSpdDown, officeSpdSame,
    meetingSpdUp, meetingSpdDown, meetingSpdSame,
    officeSamples, meetingSamples, focusDiffSamples,
  };
}
async function runPass3Evaluate(opts, cases, beforePass, afterPass, beforeDir, afterDir, triggered) {
  console.log(`[PASS3] Re-evaluating ${triggered.length} dropped/tradeoff cases via AFTER /v1/manual/evaluate...`);
  if (triggered.length === 0) return [];
  const evalSrv = await startServer(opts.afterBin, opts.afterData);
  try {
    return await runPool(triggered, opts.concurrency, async (c) => {
      const bSum = beforePass.results[c.idx];
      const aSum = afterPass.results[c.idx];
      const params = readSolveParams(c.reqPath);
      const bSched = JSON.parse(fs.readFileSync(path.join(beforeDir, `${c.idx}.json`), "utf8"));
      const aSched = JSON.parse(fs.readFileSync(path.join(afterDir, `${c.idx}.json`), "utf8"));
      let evalOk = false, evalErr = null, eb = null, ea = null;
      try {
        const [rb, ra] = await Promise.all([
          postJson(`${evalSrv.baseUrl}/v1/manual/evaluate`, buildManualEvalReq(params, bSched), 60000),
          postJson(`${evalSrv.baseUrl}/v1/manual/evaluate`, buildManualEvalReq(params, aSched), 60000),
        ]);
        if (rb.status === 200 && ra.status === 200 && rb.body?.schedule?.daily && ra.body?.schedule?.daily) {
          evalOk = true;
          eb = rb.body.schedule;
          ea = ra.body.schedule;
        } else {
          evalErr = { bStatus: rb.status, aStatus: ra.status, bErr: rb.body?.error ?? rb.body, aErr: ra.body?.error ?? ra.body };
        }
      } catch (e) {
        evalErr = String(e);
      }

      let category = "EVAL_UNAVAILABLE";
      let kb_category = "EVAL_UNAVAILABLE";
      let diff = null;
      if (evalOk) {
        const tdT = Number((ea.daily.trade - eb.daily.trade).toFixed(3));
        const tdM = Number((ea.daily.manufacture - eb.daily.manufacture).toFixed(3));
        const tdTM = Number((tdT + tdM).toFixed(3));
        const tdP = Number((ea.daily.power - eb.daily.power).toFixed(3));
        const kbB = computeKbVal(eb);
        const kbA = computeKbVal(ea);
        const tdKB = Number((kbA.kb_val - kbB.kb_val).toFixed(1));
        diff = {
          true_bT: eb.daily.trade, true_aT: ea.daily.trade, true_dT: tdT,
          true_bM: eb.daily.manufacture, true_aM: ea.daily.manufacture, true_dM: tdM,
          true_dTM: tdTM, true_dP: tdP,
          true_bSaved: kbB.saved_gold, true_aSaved: kbA.saved_gold,
          true_dSaved: Number((kbA.saved_gold - kbB.saved_gold).toFixed(1)),
          true_bKB: kbB.kb_val, true_aKB: kbA.kb_val, true_dKB: tdKB,
        };
        if (tdTM >= -0.001 && tdT >= -0.001 && tdM >= -0.001) category = "PURE_BUBBLE_SQUEEZE";
        else if (tdTM >= -0.001) category = "TRADEOFF_NEUTRAL_OR_GAIN";
        else category = "GENUINE_TM_DROP";
        kb_category = tdKB >= -1.0 ? "KB_GAIN_OR_NEUTRAL" : "KB_GENUINE_DROP";
      }
      const needDetail = kb_category === "KB_GENUINE_DROP" || category === "GENUINE_TM_DROP" || category === "EVAL_UNAVAILABLE";
      return {
        idx: c.idx, id: c.id, dirName: c.dirName, shape: c.shape,
        rotation_mode: `${bSum.rotation_mode}->${aSum.rotation_mode}`,
        profile_key: `${bSum.profile_key}->${aSum.profile_key}`,
        raw: {
          bT: bSum.trade, aT: aSum.trade, bM: bSum.manufacture, aM: aSum.manufacture,
          bTM: bSum.total, aTM: aSum.total, bSaved: bSum.saved_gold, aSaved: aSum.saved_gold,
          bKB: bSum.kb_val, aKB: aSum.kb_val,
        },
        category, kb_category, diff, eval_err: evalErr,
        before_detail: needDetail ? inspectShifts(eb || bSched) : null,
        after_detail: needDetail ? inspectShifts(ea || aSched) : null,
      };
    });
  } finally {
    await stopServer(evalSrv);
  }
}

function formatErrorList(cases, results) {
  return results
    .map((r, i) => (r.ok ? null : {
      id: cases[i].id, dirName: cases[i].dirName, shape: cases[i].shape,
      status: r.status, elapsed_ms: r.elapsed_ms, error: r.error,
    }))
    .filter(Boolean);
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const focusSet = new Set(opts.focusOps);
  const beforeDir = path.join(opts.workDir, "before_scheds");
  const afterDir = path.join(opts.workDir, "after_scheds");
  const { cases, scanned, validPlan, uniqueFound } = loadUniqueCases(opts.runsDirs, opts.limit);
  console.log(`Loaded ${cases.length} unique cases (scanned=${scanned}, validPlan=${validPlan}, unique=${uniqueFound})`);

  const beforePass = await runSolvePass("BEFORE", opts.beforeBin, opts.beforeData, cases, opts.concurrency, beforeDir, focusSet, null);
  const dropsTrigger = (c, aSum) => {
    const b = beforePass.results[c.idx];
    if (!b?.ok || !aSum?.ok) return false;
    return aSum.kb_val < b.kb_val - 5.0
      || aSum.trade < b.trade - 0.0005
      || aSum.manufacture < b.manufacture - 0.0005
      || aSum.total < b.total - 0.0005;
  };
  const afterPass = await runSolvePass("AFTER", opts.afterBin, opts.afterData, cases, opts.concurrency, afterDir, focusSet, dropsTrigger);
  const triggered = cases.filter((c) => dropsTrigger(c, afterPass.results[c.idx]));
  const pass3Details = await runPass3Evaluate(opts, cases, beforePass, afterPass, beforeDir, afterDir, triggered);

  const catCounts = {}, kbCatCounts = {};
  for (const d of pass3Details) {
    catCounts[d.category] = (catCounts[d.category] || 0) + 1;
    kbCatCounts[d.kb_category] = (kbCatCounts[d.kb_category] || 0) + 1;
  }
  const slowBoxes = cases
    .map((c) => {
      const b = beforePass.results[c.idx], a = afterPass.results[c.idx];
      if (!((b?.elapsed_ms || 0) >= 10000 || (a?.elapsed_ms || 0) >= 10000 || !b?.ok || !a?.ok)) return null;
      return {
        idx: c.idx, id: c.id, dirName: c.dirName, shape: c.shape,
        before_ms: b?.elapsed_ms || 0, after_ms: a?.elapsed_ms || 0,
        before_ok: Boolean(b?.ok), after_ok: Boolean(a?.ok),
        before_status: b?.status || 0, after_status: a?.status || 0,
        before_error: b?.ok ? null : b?.error, after_error: a?.ok ? null : a?.error,
      };
    })
    .filter(Boolean)
    .sort((x, y) => Math.max(y.before_ms, y.after_ms) - Math.max(x.before_ms, x.after_ms));

  const bothOk = cases.filter((c) => beforePass.results[c.idx]?.ok && afterPass.results[c.idx]?.ok);
  const rawTMGains = bothOk.filter((c) => afterPass.results[c.idx].total > beforePass.results[c.idx].total + 0.0005).length;
  const rawKbGains = bothOk.filter((c) => afterPass.results[c.idx].kb_val > beforePass.results[c.idx].kb_val + 5.0).length;
  const domainDiffs = computeDomainDiffs(cases, beforePass.results, afterPass.results, opts.focusOps);

  const report = {
    meta: {
      generatedAt: new Date().toISOString(),
      runsDirs: opts.runsDirs, beforeBin: opts.beforeBin, beforeData: opts.beforeData,
      afterBin: opts.afterBin, afterData: opts.afterData, focusOps: opts.focusOps,
      limit: opts.limit, scanned, validPlan, uniqueCases: cases.length, concurrency: opts.concurrency,
    },
    before: {
      ok: beforePass.results.filter((r) => r.ok).length,
      fail: beforePass.results.filter((r) => !r.ok).length,
      wallSec: beforePass.wallSec, stderrBytes: beforePass.stderrBytes,
      latency: percentiles(beforePass.results.filter((r) => r.ok).map((r) => r.elapsed_ms)),
      errors: formatErrorList(cases, beforePass.results),
    },
    after: {
      ok: afterPass.results.filter((r) => r.ok).length,
      fail: afterPass.results.filter((r) => !r.ok).length,
      wallSec: afterPass.wallSec, stderrBytes: afterPass.stderrBytes,
      latency: percentiles(afterPass.results.filter((r) => r.ok).map((r) => r.elapsed_ms)),
      errors: formatErrorList(cases, afterPass.results),
    },
    summary: {
      bothOk: bothOk.length, rawTMGains, rawKbGains,
      rawTriggeredDrops: triggered.length,
      pass3Categories: catCounts, pass3KbCategories: kbCatCounts,
      slowBoxesCount: slowBoxes.length,
    },
    domainDiffs,
    slowBoxes,
    pass3Details,
  };
  fs.mkdirSync(path.dirname(opts.reportOut), { recursive: true });
  fs.writeFileSync(opts.reportOut, JSON.stringify(report, null, 2));
  console.log("SUMMARY:", JSON.stringify({
    ...report.meta, beforeOk: report.before.ok, afterOk: report.after.ok,
    beforeLat: report.before.latency, afterLat: report.after.latency,
    summary: report.summary,
    domainDiffs: {
      changed: domainDiffs.changed, officeSpdUp: domainDiffs.officeSpdUp, officeSpdDown: domainDiffs.officeSpdDown,
      meetingSpdUp: domainDiffs.meetingSpdUp, meetingSpdDown: domainDiffs.meetingSpdDown, focusStats: domainDiffs.focusStats,
    },
  }, null, 2));
}

main().catch((e) => { console.error(e); process.exit(1); });

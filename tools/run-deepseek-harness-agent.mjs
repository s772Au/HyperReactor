#!/usr/bin/env node

import { access, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const defaultQueueRoot = resolve(repoRoot, "..", "TransferKit-local", "resource-queue");
const defaultProviderConfig = join(homedir(), ".hyperreactor", "resource-queue", "providers.local.json");
const defaultHarnessConfig = join(repoRoot, "docs", "examples", "deepseek-harness-agent.json");
const defaultHost = join(repoRoot, "kernel", "target", "release", process.platform === "win32" ? "hr-host.exe" : "hr-host");

function usage() {
  console.log("usage: node tools/run-deepseek-harness-agent.mjs [--run] [--resource ID] [--json]");
  console.log("       [--queue-root PATH] [--queue-group GROUP] [--queue-owner OWNER] [--queue-task TASK] [--queue-lease-us N]");
  console.log("       [--provider-config PATH] [--host PATH] [--self-test-seconds N] [--task-file PATH] [--candidate-path PATH]");
}

function parseArgs(argv) {
  const args = { run: false, resource: "auto", json: false, queueRoot: defaultQueueRoot,
    providerConfig: defaultProviderConfig, host: defaultHost, harnessConfig: defaultHarnessConfig,
    selfTestSeconds: "6", taskFile: null, candidatePath: null, queueGroup: "model-training",
    queueOwner: process.env.HRT_QUEUE_OWNER ?? "deepseek-harness", queueTask: process.env.HRT_QUEUE_TASK ?? null,
    queueLeaseUs: process.env.HRT_QUEUE_LEASE_US ?? String(45 * 60 * 1_000_000) };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--run") args.run = true;
    else if (arg === "--json") args.json = true;
    else if (arg === "--resource") args.resource = argv[++i] ?? "";
    else if (arg === "--queue-root") args.queueRoot = resolve(argv[++i] ?? "");
    else if (arg === "--provider-config") args.providerConfig = resolve(argv[++i] ?? "");
    else if (arg === "--host") args.host = resolve(argv[++i] ?? "");
    else if (arg === "--config") args.harnessConfig = resolve(argv[++i] ?? "");
    else if (arg === "--task-file") args.taskFile = resolve(argv[++i] ?? "");
    else if (arg === "--candidate-path") args.candidatePath = argv[++i] ?? "";
    else if (arg === "--queue-group") args.queueGroup = argv[++i] ?? "";
    else if (arg === "--queue-owner") args.queueOwner = argv[++i] ?? "";
    else if (arg === "--queue-task") args.queueTask = argv[++i] ?? "";
    else if (arg === "--queue-lease-us") args.queueLeaseUs = argv[++i] ?? "";
    else if (arg === "--self-test-seconds") args.selfTestSeconds = argv[++i] ?? "6";
    else if (arg === "--help" || arg === "-h") { usage(); process.exit(0); }
    else throw new Error(`unknown argument ${arg}`);
  }
  if (!/^\d+$/.test(args.selfTestSeconds) || Number(args.selfTestSeconds) < 1) {
    throw new Error("--self-test-seconds must be a positive integer");
  }
  if (!/^\d+$/.test(args.queueLeaseUs) || Number(args.queueLeaseUs) < 1) {
    throw new Error("--queue-lease-us must be a positive integer");
  }
  return args;
}

function runPython(args, cwd) {
  const candidates = process.env.PYTHON ? [[process.env.PYTHON, []]] : [];
  candidates.push([process.platform === "win32" ? "python" : "python3", []]);
  if (process.platform === "win32") candidates.push(["py", ["-3"]]);
  let lastError = null;
  for (const [file, prefix] of candidates) {
    const result = spawnSync(file, [...prefix, ...args], { cwd, encoding: "utf8", windowsHide: true });
    if (!result.error) return result;
    lastError = result.error;
  }
  throw new Error(`cannot start Python for resource queue: ${lastError?.message ?? "unknown error"}`);
}

function parseJsonOutput(label, result) {
  if (result.status !== 0) {
    const detail = String(result.stderr ?? "").trim().slice(-1000);
    throw new Error(`${label} failed${detail ? `: ${detail}` : ""}`);
  }
  try { return JSON.parse(result.stdout); }
  catch { throw new Error(`${label} returned invalid JSON`); }
}

function runHostProcess(file, hostArgs, options) {
  return new Promise((resolvePromise) => {
    const child = spawn(file, hostArgs, { cwd: options.cwd, env: options.env, windowsHide: true });
    let stdout = "";
    let stderr = "";
    let heartbeatError = null;
    const heartbeatIntervalMs = Math.max(1000, Math.min(60_000, Math.floor(Number(options.queueLeaseUs) / 3_000)));
    const timer = options.queueClaim ? setInterval(() => {
      const heartbeat = runPython(["queue_cli.py", "--root", options.queueRoot, "heartbeat",
        "--task", options.queueClaim.task_id, "--owner", options.queueClaim.owner,
        "--token", options.queueClaim.fence_token], options.queueRoot);
      if (heartbeat.status !== 0 && !heartbeatError) {
        heartbeatError = new Error(String(heartbeat.stderr || heartbeat.stdout || "resource queue heartbeat failed").trim());
        child.kill();
      }
    }, heartbeatIntervalMs) : null;
    const timeout = setTimeout(() => child.kill(), options.timeoutMs);
    child.stdout?.on("data", (chunk) => { stdout += chunk; });
    child.stderr?.on("data", (chunk) => { stderr += chunk; });
    const finish = (status, error = null) => {
      clearInterval(timer);
      clearTimeout(timeout);
      resolvePromise({ status, stdout, stderr, error: error ?? heartbeatError });
    };
    child.once("error", (error) => finish(1, error));
    child.once("close", (status) => finish(status ?? 1));
  });
}

function selectResource(status, requested) {
  const resources = status?.plan?.resources ?? [];
  const leases = status?.leases ?? [];
  const ready = resources.filter((item) => {
    const labels = Array.isArray(item.labels) ? item.labels : [];
    return (item.kind === "subscription" || labels.includes("deepseek"))
      && labels.includes("deepseek")
      && item.state === "ready"
      && Number(item.capacity?.subscription_concurrency ?? 0) > 0;
  });
  const selected = requested === "auto" ? ready.sort((a, b) =>
    Number(b.capacity.subscription_concurrency) - Number(a.capacity.subscription_concurrency))[0]
    : ready.find((item) => item.id === requested);
  if (!selected) {
    const visible = resources.filter((item) => String(item.id ?? "").includes("deepseek"))
      .map((item) => `${item.id}:${item.state}`).join(", ");
    throw new Error(`no ready DeepSeek subscription resource${requested === "auto" ? "" : ` named ${requested}`}${visible ? ` (${visible})` : ""}`);
  }
  const resourceLease = leases.find((lease) => lease.resource_id === selected.id);
  if (resourceLease) throw new Error(`DeepSeek resource ${selected.id} already has an active lease`);
  return { selected, leases, resourceLease: null };
}

function redact(text, secret) {
  const value = String(text ?? "");
  return secret ? value.split(secret).join("[REDACTED]") : value;
}

function emit(value, asJson) {
  console.log(asJson ? JSON.stringify(value) : [
    `resource=${value.resource}`,
    `state=${value.state}`,
    `model=${value.model}`,
    `capacity=${value.capacity}`,
    `leases=${value.leases}`,
    `mode=${value.mode}`,
    value.exit_code === undefined ? "" : `exit_code=${value.exit_code}`,
    value.model_requests === undefined ? "" : `model_requests=${value.model_requests}`,
  ].filter(Boolean).join(" "));
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const statusResult = runPython(["queue_cli.py", "--root", args.queueRoot, "status"], args.queueRoot);
  const status = parseJsonOutput("resource queue status", statusResult);
  const { selected, leases, resourceLease } = selectResource(status, args.resource);
  const providers = JSON.parse(await readFile(args.providerConfig, "utf8"));
  const provider = providers[selected.id];
  if (!provider || provider.kind !== "deepseek" || !provider.api_key || !provider.base_url || !provider.model) {
    throw new Error(`provider config for ${selected.id} is missing a DeepSeek endpoint, model, or key`);
  }
  const result = {
    resource: selected.id,
    state: selected.state,
    model: provider.model,
    provider_mode: "resource-queue/deepseek-subscription",
    capacity: Number(selected.capacity.subscription_concurrency),
    leases: leases.length,
    resource_lease: resourceLease,
    mode: args.run ? "run" : "dry-run",
    task_id: null,
    queue_task_id: null,
  };
  if (!args.run) { emit(result, args.json); return; }
  if (!args.queueTask) throw new Error("--queue-task is required with --run so the resource queue can fence this execution");

  const base = JSON.parse(await readFile(args.harnessConfig, "utf8"));
  const task = args.taskFile ? JSON.parse(await readFile(args.taskFile, "utf8")) : null;
  const candidatePath = args.candidatePath ?? task?.scope?.candidate_paths?.[0] ?? null;
  if (task?.input) {
    base.triggers[0].input.blocks[0].text = candidatePath
      ? task.input.replaceAll("{{candidate_path}}", candidatePath)
      : task.input;
    result.task_id = task.task_id ?? null;
  }
  if (task?.input_suffix) {
    const current = base.triggers[0].input.blocks?.[0]?.text ?? "";
    base.triggers[0].input.blocks[0].text = `${current}\n\n${task.input_suffix}`;
    result.task_id = task.task_id ?? result.task_id;
  }
  if (Number.isInteger(task?.max_output_tokens)
      && task.max_output_tokens >= 512
      && task.max_output_tokens <= 4096) {
    base.model.max_output = task.max_output_tokens;
    result.max_output_tokens = task.max_output_tokens;
  }
  if (task?.protocol) base.triggers[0].inference.protocol = task.protocol;
  base.model.provider = selected.id;
  base.model.model = provider.model;
  base.model.base_url = provider.base_url;
  base.model.key_env = "HRT_DEEPSEEK_API_KEY";
  base.model.send_tools = false;
  base.device.adapter = resolve(process.env.HRT_DEVICE_ADAPTER ?? join(repoRoot, "browser", "adapter.mjs"));
  base.device.url = resolve(process.env.HRT_DEVICE_URL ?? join(repoRoot, "browser", "adapter-fixture.html"));
  if (process.env.HRT_ARCHIVE_PATH) {
    base.archive = { ...(base.archive ?? {}), mode: "durable", path: resolve(process.env.HRT_ARCHIVE_PATH) };
  }
  const tempDir = await mkdtemp(join(tmpdir(), "hyperreactor-deepseek-"));
  const configPath = join(tempDir, "harness.json");
  const capturePath = join(tempDir, "proposal.json");
  await writeFile(configPath, `${JSON.stringify(base, null, 2)}\n`, "utf8");
  let queueClaim = null;
  let executionError = false;
  try {
    const claimResult = runPython(["queue_cli.py", "--root", args.queueRoot, "claim", "--group", args.queueGroup,
      "--owner", args.queueOwner, "--task", args.queueTask, "--lease-us", args.queueLeaseUs], args.queueRoot);
    queueClaim = parseJsonOutput("resource queue claim", claimResult);
    if (queueClaim.resource_id !== selected.id) {
      const release = runPython(["queue_cli.py", "--root", args.queueRoot, "release", "--task", queueClaim.task_id,
        "--owner", queueClaim.owner, "--token", queueClaim.fence_token, "--outcome", "cancelled",
        "--detail", "resource mismatch before DeepSeek host start"], args.queueRoot);
      if (release.status !== 0) throw new Error("resource queue claim selected a different resource and release failed");
      throw new Error(`queue task ${args.queueTask} is assigned to ${queueClaim.resource_id}, expected ${selected.id}`);
    }
    result.queue_task_id = queueClaim.task_id;
    result.queue_claim = { resource_id: queueClaim.resource_id, fence_epoch: queueClaim.fence_epoch };

    const env = { ...process.env, HRT_DEEPSEEK_API_KEY: provider.api_key,
      HRT_SELF_TEST_SECONDS: args.selfTestSeconds };
    const hostArgs = ["--config", configPath, "--headless", "--panel-port", "0", "--self-test"];
    if (task) hostArgs.push("--capture-model-text", capturePath);
    const child = await runHostProcess(args.host, hostArgs, {
      cwd: repoRoot, env, queueRoot: args.queueRoot, queueClaim, queueLeaseUs: args.queueLeaseUs,
      timeoutMs: (Number(args.selfTestSeconds) + 45) * 1000,
    });
    // A heartbeat failure can kill a child that happens to report status 0.
    // Preserve that control-plane failure for the lease release decision.
    executionError = Boolean(child.error);
    const stdout = redact(child.stdout, provider.api_key);
    const stderr = redact(child.stderr, provider.api_key);
    const lines = stdout.trim().split(/\r?\n/).filter(Boolean);
    let summary = null;
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      try { summary = JSON.parse(lines[i]); break; } catch { /* host logs precede the summary */ }
    }
    result.exit_code = child.status ?? 1;
    result.model_requests = summary?.model_requests ?? 0;
    result.outcome = summary?.outcome ?? (child.error ? "spawn_error" : "unknown");
    result.capture_status = task ? "missing" : "not_requested";
    const evidenceDir = join(repoRoot, ".orchestrator", "evidence");
    await mkdir(evidenceDir, { recursive: true });
    const evidencePath = join(evidenceDir, `deepseek-harness-${Date.now()}.json`);
    result.evidence = relative(repoRoot, evidencePath).replaceAll("\\", "/");
    await writeFile(evidencePath, JSON.stringify({ resource: result.resource, model: result.model,
      provider_mode: result.provider_mode,
      task_id: result.task_id,
      queue_state: result.state, capacity: result.capacity, leases: result.leases, exit_code: result.exit_code,
      outcome: result.outcome, model_requests: result.model_requests,
      max_output_tokens: result.max_output_tokens ?? null,
      capture_status: result.capture_status, stdout, stderr }, null, 2) + "\n", "utf8");
    if (task) {
      try {
        await access(capturePath);
        const captured = JSON.parse(await readFile(capturePath, "utf8"));
        const captureMeta = {
          present: captured.present === true,
          text_bytes: Number.isInteger(captured.text_bytes) ? captured.text_bytes : 0,
          output_types: Array.isArray(captured.output_types) ? captured.output_types.slice(0, 16) : [],
          event_types: Array.isArray(captured.event_types) ? captured.event_types.slice(0, 32) : [],
          failure_kind: typeof captured.failure_kind === "string" ? captured.failure_kind : null,
        };
        if (captured.present !== true || typeof captured.text !== "string" || !captured.text.trim()) {
          result.capture_status = "empty";
          const evidence = JSON.parse(await readFile(evidencePath, "utf8"));
          evidence.capture_status = result.capture_status;
          evidence.capture = captureMeta;
          await writeFile(evidencePath, `${JSON.stringify(evidence, null, 2)}\n`, "utf8");
          result.proposal = null;
          emit(result, args.json);
          if (child.error) throw child.error;
          if (child.status !== 0) process.exitCode = child.status ?? 1;
          return;
        }
        result.capture_status = "captured";
        const proposalPath = join(evidenceDir, `deepseek-proposal-${Date.now()}.json`);
        result.proposal = relative(repoRoot, proposalPath).replaceAll("\\", "/");
        let proposal = captured;
        if (typeof captured.text === "string") {
          try { proposal = JSON.parse(captured.text); } catch { proposal = captured; }
        }
        await writeFile(proposalPath, `${JSON.stringify(proposal, null, 2)}\n`, "utf8");
        const evidence = JSON.parse(await readFile(evidencePath, "utf8"));
        evidence.proposal = result.proposal;
        evidence.capture_status = result.capture_status;
        evidence.capture = captureMeta;
        await writeFile(evidencePath, `${JSON.stringify(evidence, null, 2)}\n`, "utf8");
      } catch {
        result.proposal = null;
        result.capture_status = "missing";
      }
    }
    emit(result, args.json);
    if (child.error) throw child.error;
    if (child.status !== 0) process.exitCode = child.status ?? 1;
  } finally {
    await rm(tempDir, { recursive: true, force: true });
    if (queueClaim) {
      const outcome = result.exit_code === 0 && !executionError ? "done" : "failed";
      const release = runPython(["queue_cli.py", "--root", args.queueRoot, "release", "--task", queueClaim.task_id,
        "--owner", queueClaim.owner, "--token", queueClaim.fence_token, "--outcome", outcome,
        "--detail", `DeepSeek harness ${result.outcome ?? "failed"}`], args.queueRoot);
      if (release.status !== 0) console.error(`resource queue release failed: ${String(release.stderr || release.stdout).trim()}`);
    }
  }
}

main().catch((error) => {
  console.error(`deepseek harness bridge: ${error.message}`);
  process.exitCode = 1;
});


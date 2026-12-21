// Transparent evidence tee around the shipped browser adapter. It forwards every
// line unchanged; it only records the wire and saves raw capture images.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { createInterface } from 'node:readline';
const real = process.env.HRT_WAVE2_REAL_ADAPTER;
const logPath = process.env.HRT_WAVE2_ADAPTER_LOG;
const shotsDir = process.env.HRT_WAVE2_SHOTS_DIR;
if (!real || !logPath || !shotsDir) { console.error('tee-adapter: HRT_WAVE2_REAL_ADAPTER / HRT_WAVE2_ADAPTER_LOG / HRT_WAVE2_SHOTS_DIR required'); process.exit(2); }
fs.mkdirSync(path.dirname(logPath), { recursive: true }); fs.mkdirSync(shotsDir, { recursive: true });
let seq = 0;
const rec = (obj) => fs.appendFileSync(logPath, JSON.stringify(obj) + '\n');
const argv = [real, ...process.argv.slice(2)];
rec({ dir: 'harness', type: 'spawn', wrapper_pid: process.pid, argv, node: process.version, time_ms: Date.now() });
const child = spawn(process.execPath, argv, { stdio: ['pipe', 'pipe', 'pipe'], env: process.env });
rec({ dir: 'harness', type: 'spawned', child_pid: child.pid, time_ms: Date.now() });
const out = createInterface({ input: child.stdout, crlfDelay: Infinity });
out.on('line', (line) => {
  let parsed = null; try { parsed = JSON.parse(line); } catch {}
  let logged = parsed ?? line;
  if (parsed && parsed.type === 'capture' && parsed.frame && typeof parsed.frame.bytes === 'string') {
    try {
      const buf = Buffer.from(parsed.frame.bytes, 'base64');
      const ext = parsed.frame.format === 'png' ? 'png' : 'jpg';
      const sha = crypto.createHash('sha256').update(buf).digest('hex');
      const name = String(parsed.id ?? 'x').padStart(4, '0') + '-' + (++seq) + '.' + ext;
      fs.writeFileSync(path.join(shotsDir, name), buf);
      rec({ dir: 'shot', wall_ms: Date.now(), name, format: parsed.frame.format, w: parsed.frame.w, h: parsed.frame.h, bytes: buf.length, sha256: sha, id: parsed.id });
      logged = { ...parsed, frame: { ...parsed.frame, bytes: '<raw-saved ' + name + ' bytes=' + buf.length + ' sha256=' + sha + '>' } };
    } catch (error) { rec({ dir: 'shot_error', wall_ms: Date.now(), message: String(error) }); }
  }
  rec({ dir: 'from_adapter', seq: ++seq, wall_ms: Date.now(), msg: logged });
  process.stdout.write(line + '\n');
});
child.stderr.on('data', (chunk) => { const text = chunk.toString(); process.stderr.write(chunk); rec({ dir: 'stderr', wall_ms: Date.now(), text }); });
const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on('line', (line) => {
  if (!line.trim()) return;
  let parsed = null; try { parsed = JSON.parse(line); } catch {}
  rec({ dir: 'to_adapter', seq: ++seq, wall_ms: Date.now(), msg: parsed ?? line });
  try { child.stdin.write(line + '\n'); } catch (error) { rec({ dir: 'harness', type: 'write_error', message: String(error) }); }
});
input.on('close', () => { try { child.stdin.end(); } catch {} });
child.on('exit', (code, signal) => {
  rec({ dir: 'harness', type: 'exit', wall_ms: Date.now(), child_code: code, child_signal: signal });
  process.exit(code ?? (signal ? 1 : 0));
});
child.on('error', (error) => { rec({ dir: 'harness', type: 'error', wall_ms: Date.now(), message: String(error) }); process.stderr.write('tee-adapter: ' + String(error) + '\n'); process.exit(1); });
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) { try { process.on(signal, () => { try { child.kill(signal); } catch {} }); } catch {} }

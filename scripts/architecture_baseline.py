#!/usr/bin/env python3
"""Reproducible architecture metrics for the HyperReactor public baseline.

Stdlib-only (Python 3.11+ for tomllib). Defaults to the repository that
contains this script. Every metric is derived from files in the checkout;
the only subprocess is read-only `git` metadata. Run:

    python scripts/architecture_baseline.py --rev 42158a9acd06fde15db050d1594824922a991d4d --out /tmp/architecture-baseline.json

Use --rev to evaluate a fixed git tree through `git archive` without depending
on the current checkout or worktree metadata. Without --rev, metrics describe
the selected checkout (--root or the repository containing this script).
The JSON output is the raw evidence behind docs/architecture/BASELINE.md and
omits absolute local paths.
"""

from __future__ import annotations

import argparse
import atexit
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from collections import Counter, defaultdict
from datetime import datetime, timezone
from pathlib import Path

EXCLUDE_DIRS = {'.git', 'target', 'node_modules', '__pycache__'}
TEXT_EXTS = {'.rs', '.md', '.mjs', '.js', '.html', '.css', '.json', '.jsonl', '.yml', '.yaml', '.toml', '.sh', '.py', '.txt', '.ps1', '.patch', '.tsv'}
IDENT_RE = re.compile(r'^[A-Za-z_][A-Za-z0-9_]*$')
TOKEN_RE = re.compile(r'[A-Za-z_][A-Za-z0-9_]*|::|[{}]')


def relposix(path: Path, root: Path) -> str:
    return path.relative_to(root).as_posix()


def git(root: Path, *args: str):
    try:
        p = subprocess.run(['git', *args], cwd=root, capture_output=True, text=True, encoding='utf-8', errors='replace', timeout=30)
        if p.returncode != 0:
            return None
        return p.stdout.strip()
    except Exception:
        return None


def strip_rust(src: str) -> str:
    """Blank comments and string/char literal contents, preserving newlines and offsets."""
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c == '/' and i + 1 < n and src[i + 1] == '/':
            j = src.find('\n', i)
            if j == -1:
                j = n
            out.append(' ' * (j - i))
            i = j
            continue
        if c == '/' and i + 1 < n and src[i + 1] == '*':
            depth = 1
            j = i + 2
            out.append('  ')
            while j < n and depth > 0:
                if src.startswith('/*', j):
                    depth += 1; out.append('  '); j += 2
                elif src.startswith('*/', j):
                    depth -= 1; out.append('  '); j += 2
                else:
                    out.append('\n' if src[j] == '\n' else ' '); j += 1
            i = j
            continue
        prev_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == '_')
        if c in 'brc' and not prev_ident:
            m = re.match(r'(?:b|c)?r(#*)"', src[i:])
            if m:
                closing = '"' + m.group(1)
                j = src.find(closing, i + m.end())
                if j == -1:
                    j = n
                else:
                    j += len(closing)
                out.append(re.sub(r'[^\n]', ' ', src[i:j]))
                i = j
                continue
            if c in 'bc' and i + 1 < n and src[i + 1] == '"':
                j = i + 2
                while j < n:
                    if src[j] == '\\':
                        j += 2; continue
                    if src[j] == '"':
                        j += 1; break
                    j += 1
                out.append(re.sub(r'[^\n]', ' ', src[i:j]))
                i = j
                continue
        if c == '"':
            j = i + 1
            while j < n:
                if src[j] == '\\':
                    j += 2; continue
                if src[j] == '"':
                    j += 1; break
                j += 1
            out.append(re.sub(r'[^\n]', ' ', src[i:j]))
            i = j
            continue
        if c == "'":
            m = re.match(r"'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.))'", src[i:])
            if not m and i + 2 < n and src[i + 1] != "'" and src[i + 2] == "'":
                m = re.match(r"'[^']'", src[i:])
            if m:
                out.append(re.sub(r'[^\n]', ' ', m.group(0)))
                i += len(m.group(0))
                continue
        out.append(c)
        i += 1
    return ''.join(out)


def file_module_parts(rel: str) -> tuple[str, ...] | None:
    parts = tuple(rel.split('/'))
    if parts == ('lib.rs',):
        return ()
    if parts[0] == 'bin':
        return None  # separate binary crate / examples, not the library module tree
    if parts[-1] == 'mod.rs':
        return tuple(parts[:-1])
    return tuple(parts[:-1]) + (Path(parts[-1]).stem,)


def parse_lib_modules(lib_text: str):
    declared = []
    pending = []
    for lineno, line in enumerate(lib_text.splitlines(), 1):
        s = line.strip()
        m_attr = re.match(r'^#\[cfg\((.*)\)\]\s*$', s)
        if m_attr:
            pending.append(m_attr.group(1))
            continue
        m_mod = re.match(r'^(pub\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;', s)
        if m_mod:
            declared.append({'name': m_mod.group(2), 'pub': bool(m_mod.group(1)), 'cfg': pending[:], 'line': lineno})
            pending = []
            continue
        if s == '' or s.startswith('//'):
            continue
        pending = []
    return declared


def analyze_dependencies(src_files, top_modules, declared_map):
    """Extract top-level module edges from crate:: and super:: paths."""
    edge_counts = defaultdict(lambda: {'crate': 0, 'super': 0, 'files': set()})
    for rel, raw in src_files.items():
        parts = file_module_parts(rel)
        if parts is None or not parts:
            continue  # bin/ examples and crate root are outside the module graph
        src_top = parts[0]
        if src_top not in top_modules:
            continue
        cleaned = strip_rust(raw)
        tokens = TOKEN_RE.findall(cleaned)
        stack = list(parts)
        frames = []
        i = 0
        nt = len(tokens)
        while i < nt:
            t = tokens[i]
            if t == 'mod' and i + 2 < nt and IDENT_RE.match(tokens[i + 1]) and tokens[i + 2] == '{':
                name = tokens[i + 1]
                stack.append(name)
                frames.append(name)
                i += 3
                continue
            if t == '{':
                frames.append(None)
                i += 1
                continue
            if t == '}':
                if frames:
                    fr = frames.pop()
                    if fr is not None:
                        stack.pop()
                i += 1
                continue
            if t == 'crate' and i + 2 < nt and tokens[i + 1] == '::' and IDENT_RE.match(tokens[i + 2]):
                target = tokens[i + 2]
                if target in top_modules and target != src_top:
                    e = edge_counts[(src_top, target)]
                    e['crate'] += 1
                    e['files'].add(rel)
                i += 3
                continue
            if t == 'super' and i + 1 < nt and tokens[i + 1] == '::':
                k = 0
                j = i
                while j + 1 < nt and tokens[j] == 'super' and tokens[j + 1] == '::':
                    k += 1
                    j += 2
                cand = tokens[j] if j < nt and IDENT_RE.match(tokens[j]) else None
                target = None
                if k < len(stack):
                    resolved = stack[:len(stack) - k]
                    target = resolved[0] if resolved else (cand if cand in top_modules else None)
                else:
                    target = cand if cand in top_modules else None
                if target in top_modules and target != src_top:
                    e = edge_counts[(src_top, target)]
                    e['super'] += 1
                    e['files'].add(rel)
                i = j
                continue
            i += 1
    edges = []
    for (src, tgt), e in sorted(edge_counts.items()):
        weight = e['crate'] + e['super']
        edges.append({'src': src, 'dst': tgt, 'weight': weight, 'crate': e['crate'], 'super': e['super'], 'files': len(e['files'])})
    nodes = sorted(top_modules)
    adj = defaultdict(list)
    for e in edges:
        adj[e['src']].append(e['dst'])
    index = 0
    indices = {}
    low = {}
    onstack = set()
    st = []
    sccs = []

    def strong(v):
        nonlocal index
        indices[v] = index; low[v] = index; index += 1
        st.append(v); onstack.add(v)
        for w in adj.get(v, []):
            if w not in indices:
                strong(w)
                low[v] = min(low[v], low[w])
            elif w in onstack:
                low[v] = min(low[v], indices[w])
        if low[v] == indices[v]:
            comp = []
            while True:
                w = st.pop(); onstack.discard(w); comp.append(w)
                if w == v:
                    break
            if len(comp) > 1:
                comp.sort(); sccs.append(comp)
    for v in nodes:
        if v not in indices:
            strong(v)
    sccs.sort(key=lambda c: (-len(c), c))
    edge_map = {(e['src'], e['dst']): e for e in edges}
    bidirectional = []
    for (a, b), e in sorted(edge_map.items()):
        if a < b and (b, a) in edge_map:
            r = edge_map[(b, a)]
            bidirectional.append({'a': a, 'b': b, 'a_to_b': e['weight'], 'b_to_a': r['weight'], 'total': e['weight'] + r['weight']})
    bidirectional.sort(key=lambda x: (-x['total'], x['a'], x['b']))
    strong_pairs = [x for x in bidirectional if x['total'] >= 3]
    mermaid_lines = ['flowchart LR']
    for n in nodes:
        mermaid_lines.append(f'  {n}')
    for x in bidirectional:
        mermaid_lines.append(f"  {x['a']} <-->|{x['a_to_b']}/{x['b_to_a']}| {x['b']}")
    return {'edge_count': len(edges), 'edges': edges, 'sccs': sccs, 'bidirectional': bidirectional, 'strong_bidirectional': strong_pairs, 'mermaid_bidirectional': '\n'.join(mermaid_lines)}


def estimate_inline_tests(raw: str):
    """Estimate lines covered by #[cfg(test)] mod blocks using stripped braces."""
    cleaned = strip_rust(raw)
    raw_lines = raw.split('\n')
    cls = cleaned.split('\n')
    n = len(raw_lines)
    marked = [False] * n
    blocks = 0
    i = 0
    attr_re = re.compile(r'#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]')
    while i < n:
        if attr_re.search(raw_lines[i]):
            start = i
            open_line = None
            for j in range(i, min(n, i + 12)):
                if re.search(r'\bmod\s+\w+\s*\{', cls[j]):
                    open_line = j; break
                txt = raw_lines[j].strip()
                if j > i and txt and not txt.startswith('#['):
                    break
            if open_line is not None:
                depth = 0
                end = None
                for k in range(open_line, n):
                    depth += cls[k].count('{') - cls[k].count('}')
                    if depth <= 0:
                        end = k; break
                if end is not None:
                    for k in range(start, end + 1):
                        marked[k] = True
                    blocks += 1
                    i = end + 1
                    continue
        i += 1
    return {'inline_test_lines': sum(marked), 'blocks': blocks}


def count_cfg(lines):
    features = Counter()
    categories = Counter()
    attr_count = 0
    for line in lines:
        if '#[cfg(' not in line.replace(' ', ''):
            continue
        # normalize for matching
        norm = re.sub(r'\s+', '', line)
        if '#[cfg(' not in norm:
            continue
        attr_count += 1
        for f in re.findall(r'feature\s*=\s*"([^"]+)"', line):
            features[f] += 1
        for key in ('windows', 'unix'):
            if re.search(r'\b' + key + r'\b', line):
                categories[key] += 1
        for key in ('target_os', 'target_arch', 'target_env', 'target_family', 'test'):
            if key in line:
                categories[key] += 1
    return {'attr_count': attr_count, 'features': dict(sorted(features.items())), 'categories': dict(sorted(categories.items()))}


def collect_pub_items(raw: str):
    cleaned = strip_rust(raw)
    counts = Counter()
    for line in cleaned.split('\n'):
        m = re.match(r'^\s*pub\s+(?:async\s+|unsafe\s+|const\s+)?(fn|struct|enum|trait|type|const|static|mod|use|union)\b', line)
        if m:
            counts['pub_' + m.group(1)] += 1
        if re.match(r'^\s*pub\s*\(\s*crate\s*\)\s+', line):
            counts['pub_crate'] += 1
    return counts


def count_impl_methods(raw: str, type_name: str):
    cleaned = strip_rust(raw)
    names = []
    for m in re.finditer(r'\bimpl\s+' + re.escape(type_name) + r'\s*\{', cleaned):
        start = m.end() - 1
        depth = 0
        end = len(cleaned)
        for k in range(start, len(cleaned)):
            ch = cleaned[k]
            if ch == '{':
                depth += 1
            elif ch == '}':
                depth -= 1
                if depth == 0:
                    end = k + 1; break
        body = raw[start:end]
        for pm in re.finditer(r'\bpub\s+(?:async\s+|const\s+|unsafe\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)', body):
            names.append(pm.group(1))
    return names


def doc_and_attrs(raw_lines, def_index):
    # def_index is 0-based
    j = def_index - 1
    attrs = []
    while j >= 0 and raw_lines[j].strip().startswith('#['):
        attrs.append(raw_lines[j].strip())
        j -= 1
    doc = []
    while j >= 0 and raw_lines[j].strip().startswith('///'):
        doc.append(raw_lines[j].strip()[3:].strip())
        j -= 1
    return ' '.join(reversed(doc)), list(reversed(attrs))


def expand_features(features: dict, name: str):
    seen = set()
    result = []

    def walk(n):
        if n in seen:
            return
        seen.add(n)
        for item in features.get(n, []):
            if item.startswith('dep:') or '/' in item:
                result.append(item)
            else:
                walk(item)
    walk(name)
    return sorted(set(result))


def export_rev(repo: Path, rev: str) -> tuple[Path, str]:
    resolved = git(repo, 'rev-parse', f'{rev}^{{commit}}')
    if not resolved:
        raise SystemExit(f'not a git object: {rev}')
    p = subprocess.run(['git', 'archive', '--format=tar', resolved], cwd=repo, capture_output=True, timeout=120)
    if p.returncode != 0:
        raise SystemExit(f'git archive failed for {rev}')
    tmp = Path(tempfile.mkdtemp(prefix='hr-arch-baseline-'))
    with tarfile.open(fileobj=io.BytesIO(p.stdout), mode='r:') as tf:
        try:
            tf.extractall(tmp, filter='data')
        except TypeError:  # Python < 3.12 has no extraction filter argument
            tf.extractall(tmp)
    return tmp, resolved


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--root', default=None, help='checkout or exported tree root (default: this repository)')
    ap.add_argument('--rev', default=None, help='evaluate a git revision; requires git and exports through git archive')
    ap.add_argument('--out', default=None)
    args = ap.parse_args()
    repo_root = Path(__file__).resolve().parent.parent
    repo_git = Path(args.root).resolve() if args.root else repo_root
    temp_root = None
    if args.rev:
        temp_root, resolved_rev = export_rev(repo_git, args.rev)
        atexit.register(shutil.rmtree, temp_root, ignore_errors=True)
        root = temp_root
    else:
        resolved_rev = None
        root = repo_git
    kernel = root / 'kernel'
    srcdir = kernel / 'src'
    data = {'meta': {'generated_at': datetime.now().astimezone().isoformat(timespec='seconds'), 'source': f'git archive {resolved_rev}' if resolved_rev else 'checkout', 'python': sys.version.split()[0], 'note': 'All source metrics are computed from the selected tree; comments/strings are stripped for reference scanning; absolute paths are not recorded.'}}

    # ---- git ----
    data['git'] = {
        'commit': resolved_rev or git(repo_git, 'rev-parse', 'HEAD'),
        'branch': 'detached' if resolved_rev else git(repo_git, 'rev-parse', '--abbrev-ref', 'HEAD'),
        'origin_main': None if resolved_rev else git(repo_git, 'rev-parse', 'origin/main'),
        'ahead_behind_origin_main': None if resolved_rev else git(repo_git, 'rev-list', '--left-right', '--count', 'origin/main...HEAD'),
        'commit_date': git(repo_git, 'log', '-1', '--format=%cI', resolved_rev or 'HEAD'),
        'commit_subject': git(repo_git, 'log', '-1', '--format=%s', resolved_rev or 'HEAD'),
        'origin_main_date': None if resolved_rev else git(repo_git, 'log', '-1', '--format=%cI', 'origin/main'),
    }

    # ---- manifests ----
    cargo_toml = tomllib.loads((kernel / 'Cargo.toml').read_text(encoding='utf-8'))
    lock = tomllib.loads((kernel / 'Cargo.lock').read_text(encoding='utf-8'))
    lock_pkgs = lock.get('package', [])
    pkg_json = json.loads((root / 'package.json').read_text(encoding='utf-8'))
    pkg_lock = json.loads((root / 'package-lock.json').read_text(encoding='utf-8'))
    deps = cargo_toml.get('dependencies', {})
    target_deps = cargo_toml.get('target', {})
    features = cargo_toml.get('features', {})
    deps_summary = []
    for name, spec in deps.items():
        if isinstance(spec, str):
            deps_summary.append({'name': name, 'version': spec, 'optional': False, 'features': [], 'default_features': True, 'target': None})
        else:
            deps_summary.append({'name': name, 'version': spec.get('version'), 'optional': bool(spec.get('optional', False)), 'features': spec.get('features', []), 'default_features': spec.get('default-features', True), 'target': None})
    for cfg, table in target_deps.items():
        for name, spec in table.get('dependencies', {}).items():
            if isinstance(spec, str):
                deps_summary.append({'name': name, 'version': spec, 'optional': False, 'features': [], 'default_features': True, 'target': cfg})
            else:
                deps_summary.append({'name': name, 'version': spec.get('version'), 'optional': bool(spec.get('optional', False)), 'features': spec.get('features', []), 'default_features': spec.get('default-features', True), 'target': cfg})
    key_lock = ['base64', 'foldhash', 'jpeg-encoder', 'png', 'rusqlite', 'serde', 'serde_json', 'ureq', 'zune-jpeg', 'windows-sys', 'libsqlite3-sys', 'native-tls', 'security-framework', 'core-foundation', 'openssl-sys', 'hashlink', 'flate2', 'crc32fast']
    lock_summary = {}
    for name in key_lock:
        lock_summary[name] = sorted(p['version'] for p in lock_pkgs if p['name'] == name)
    data['manifests'] = {
        'cargo': {'package': {k: cargo_toml.get('package', {}).get(k) for k in ('name', 'version', 'edition', 'license', 'publish')}, 'dependencies': deps_summary, 'features': features, 'feature_expansion': {k: expand_features(features, k) for k in features}, 'declared_examples': cargo_toml.get('example', []), 'bins': cargo_toml.get('bin', []), 'profile': cargo_toml.get('profile', {})},
        'cargo_lock': {'package_count': len(lock_pkgs), 'key_versions': lock_summary, 'kernel_direct_dependencies': next((p.get('dependencies', []) for p in lock_pkgs if p['name'] == 'hyperreactor-kernel'), [])},
        'package_json': {'name': pkg_json.get('name'), 'scripts': pkg_json.get('scripts', {}), 'devDependencies': pkg_json.get('devDependencies', {})},
        'package_lock': {'lockfileVersion': pkg_lock.get('lockfileVersion'), 'root_devDependencies': pkg_lock.get('packages', {}).get('', {}).get('devDependencies', {}), 'playwright_core': pkg_lock.get('packages', {}).get('node_modules/playwright-core', {}).get('version'), 'node_engines': pkg_lock.get('packages', {}).get('node_modules/playwright-core', {}).get('engines', {})},
    }

    # ---- file walk + buckets ----
    files = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in EXCLUDE_DIRS)
        for fn in sorted(filenames):
            p = Path(dirpath) / fn
            if not p.is_file() or p.is_symlink():
                continue
            rel = relposix(p, root)
            if rel == '.git' or rel.startswith('.git/'):
                continue
            ext = p.suffix.lower()
            b = p.stat().st_size
            nlines = None
            text = None
            if ext in TEXT_EXTS:
                try:
                    text = p.read_text(encoding='utf-8')
                    nlines = len(text.splitlines())
                except UnicodeDecodeError:
                    text = None
            files.append({'path': rel, 'ext': ext, 'bytes': b, 'lines': nlines, '_text': text})
    def bucket_of(rel: str) -> str:
        if rel.startswith('kernel/src/'):
            return 'kernel/src'
        if rel.startswith('kernel/tests/'):
            return 'kernel/tests'
        if rel.startswith('kernel/examples/'):
            return 'kernel/examples'
        if rel.startswith('kernel/benchmarks/'):
            return 'kernel/benchmarks'
        if rel.startswith('browser/'):
            return 'browser'
        if rel.startswith('desktop/'):
            return 'desktop'
        if rel.startswith('docs/'):
            return 'docs'
        if rel.startswith('research/'):
            return 'research'
        if rel.startswith('.github/'):
            return '.github'
        if rel.startswith('kernel/'):
            return 'kernel/other'
        if rel.startswith('scripts/'):
            return 'scripts'
        return 'root'
    buckets = defaultdict(lambda: {'files': 0, 'bytes': 0, 'text_files': 0, 'lines': 0})
    for f in files:
        b = buckets[bucket_of(f['path'])]
        b['files'] += 1
        b['bytes'] += f['bytes']
        if f['lines'] is not None:
            b['text_files'] += 1
            b['lines'] += f['lines']
    data['directories'] = {'buckets': dict(sorted(buckets.items())), 'tracked_text_note': 'Excludes .git (directory or worktree file), target, node_modules; scripts/ has its own bucket when present; binary/unknown extensions count bytes/files only.'}

    # ---- source files ----
    src_files = {}
    for f in files:
        if f['path'].startswith('kernel/src/') and f['ext'] == '.rs' and f['_text'] is not None:
            src_files[f['path'][len('kernel/src/'):]] = f['_text']
    lib_text = src_files.get('lib.rs', '')
    declared = parse_lib_modules(lib_text)
    declared_map = {d['name']: d for d in declared}
    top_modules = set(declared_map)

    # ---- module stats ----
    module_stats = {}
    for name in sorted(top_modules):
        module_stats[name] = {'name': name, 'gate': declared_map[name].get('cfg', []), 'files': 0, 'bytes': 0, 'raw_lines': 0, 'inline_test_lines': 0, 'non_test_lines': 0, 'inline_test_blocks': 0, 'pub_items': Counter(), 'first_doc': ''}
    # Files referenced through #[path] or include_str! from other files (e.g. bin helpers).
    def norm_rel(base_rel: str, target: str) -> str:
        merged = (Path(base_rel).parent / target).as_posix()
        parts = []
        for comp in merged.split('/'):
            if comp == '..':
                if parts:
                    parts.pop()
            elif comp not in ('', '.'):
                parts.append(comp)
        return '/'.join(parts)
    path_refs = defaultdict(list)
    include_refs = defaultdict(list)
    for rel, raw in src_files.items():
        for m in re.finditer(r'#\s*\[\s*path\s*=\s*"([^"]+\.rs)"\s*\]', raw):
            path_refs[norm_rel(rel, m.group(1))].append(rel)
        for m in re.finditer(r'include_str!\s*\(\s*"([^"]+\.rs)"\s*\)', raw):
            include_refs[norm_rel(rel, m.group(1))].append(rel)
    file_metrics = []
    category_totals = defaultdict(lambda: {'files': 0, 'bytes': 0, 'raw_lines': 0, 'inline_test_lines': 0, 'non_test_lines': 0})
    undeclared = []
    for rel in sorted(src_files):
        raw = src_files[rel]
        parts = file_module_parts(rel)
        if rel == 'lib.rs':
            category = 'root-lib'; top = None
        elif rel.startswith('bin/'):
            category = 'bin-target'; top = None
        elif parts and parts[0] in top_modules:
            category = 'library-module'; top = parts[0]
        elif rel in path_refs:
            category = 'bin-path-module'; top = None
        elif rel in include_refs:
            category = 'included-text'; top = None
        else:
            category = 'undeclared-orphan'; top = None
        est = estimate_inline_tests(raw)
        nlines = len(raw.splitlines())
        nbytes = len(raw.encode('utf-8'))
        non_test = nlines - est['inline_test_lines']
        pubs = collect_pub_items(raw)
        if top and top in module_stats:
            st = module_stats[top]
            st['files'] += 1; st['bytes'] += nbytes; st['raw_lines'] += nlines
            st['inline_test_lines'] += est['inline_test_lines']
            st['inline_test_blocks'] += est['blocks']; st['non_test_lines'] += non_test
            st['pub_items'].update(pubs)
            if not st['first_doc']:
                for ln in raw.splitlines():
                    if ln.strip().startswith('//!'):
                        st['first_doc'] = ln.strip()[3:].strip(); break
        ct = category_totals[category]
        ct['files'] += 1; ct['bytes'] += nbytes; ct['raw_lines'] += nlines
        ct['inline_test_lines'] += est['inline_test_lines']; ct['non_test_lines'] += non_test
        if category not in ('library-module', 'root-lib', 'bin-target'):
            undeclared.append({'path': 'kernel/src/' + rel, 'category': category, 'referenced_by': sorted(set(path_refs.get(rel, []) + include_refs.get(rel, []))), 'raw_lines': nlines, 'non_test_lines': non_test})
        file_metrics.append({'path': 'kernel/src/' + rel, 'category': category, 'module': top, 'raw_lines': nlines, 'inline_test_lines': est['inline_test_lines'], 'non_test_lines': non_test, 'inline_test_blocks': est['blocks'], 'bytes': nbytes})
    modules_out = []
    for name in sorted(module_stats):
        st = module_stats[name]
        modules_out.append({'name': name, 'gate': st['gate'], 'files': st['files'], 'bytes': st['bytes'], 'raw_lines': st['raw_lines'], 'inline_test_lines': st['inline_test_lines'], 'inline_test_blocks': st['inline_test_blocks'], 'non_test_lines': st['non_test_lines'], 'pub_items': dict(st['pub_items']), 'first_doc': st['first_doc']})
    root_est = estimate_inline_tests(lib_text)
    root_stats = {'files': 1, 'bytes': len(lib_text.encode('utf-8')), 'raw_lines': len(lib_text.splitlines()), 'inline_test_lines': root_est['inline_test_lines'], 'non_test_lines': len(lib_text.splitlines()) - root_est['inline_test_lines'], 'inline_test_blocks': root_est['blocks']}
    data['modules'] = {'declared_count': len(declared), 'declared': declared, 'stats': modules_out, 'root_lib': root_stats, 'undeclared_files': undeclared, 'source_categories': dict(sorted(category_totals.items())), 'note': 'Top-level module stats cover only files declared in lib.rs. lib.rs root, bin/, #[path] bin modules and include_str! text are reported separately; non_test_lines subtracts estimated #[cfg(test)] mod blocks.'}

    # ---- dependency graph ----
    data['dependencies'] = analyze_dependencies(src_files, top_modules, declared_map)

    # ---- external dep usage roughly ----
    ident_by_crate = {'base64': 'base64', 'foldhash': 'foldhash', 'jpeg-encoder': 'jpeg_encoder', 'png': 'png', 'rusqlite': 'rusqlite', 'serde': 'serde', 'serde_json': 'serde_json', 'ureq': 'ureq', 'zune-jpeg': 'zune_jpeg', 'windows-sys': 'windows_sys'}
    dep_refs = {k: Counter() for k in ident_by_crate}
    for rel, raw in src_files.items():
        parts = file_module_parts(rel)
        top = parts[0] if parts else '(root)'
        cleaned = strip_rust(raw)
        for dep, ident in ident_by_crate.items():
            cnt = len(re.findall(r'\b' + re.escape(ident) + r'\s*::', cleaned))
            if cnt:
                dep_refs[dep][top] += cnt
    dep_refs_out = {}
    for dep, counter in dep_refs.items():
        dep_refs_out[dep] = {'total_path_refs': sum(counter.values()), 'by_module': dict(sorted(counter.items(), key=lambda kv: (-kv[1], kv[0])))}
    data['external_dep_usage'] = {'note': 'Counts `ident::` path references in stripped src; derive macros and macro-only imports are undercounted.', 'crates': dep_refs_out}

    # ---- public API ----
    pub_use = [{'line': m.start(), 'text': m.group(0)} for m in re.finditer(r'^\s*pub\s+use\s+[^;]+;', lib_text, re.M)]
    root_defs = []
    lib_lines = lib_text.splitlines()
    for idx, line in enumerate(lib_lines):
        m = re.match(r'^pub\s+(enum|struct|trait|type|const|static|fn)\s+([A-Za-z_][A-Za-z0-9_]*)', line)
        if m:
            doc, attrs = doc_and_attrs(lib_lines, idx)
            root_defs.append({'kind': m.group(1), 'name': m.group(2), 'line': idx + 1, 'attrs': attrs, 'doc': doc})
    data['public_api'] = {'lib_pub_mod_count': len(declared), 'lib_pub_mods': [{'name': d['name'], 'cfg': d['cfg'], 'line': d['line'], 'pub': d['pub']} for d in declared], 'lib_pub_uses': pub_use, 'lib_root_items': root_defs}

    # key type resolution
    module_files = defaultdict(list)
    for rel in sorted(src_files):
        parts = file_module_parts(rel)
        if parts is None:
            continue
        for k in range(1, len(parts) + 1):
            module_files['::'.join(parts[:k])].append(rel)
    key_types = [
        ('lib', 'Ring', 'enum'), ('lib', 'Handle', 'struct'), ('lib', 'Turn', 'struct'), ('lib', 'Rights', 'struct'),
        ('lib', 'Decision', 'enum'), ('lib', 'Outcome', 'enum'), ('lib', 'Kernel', 'struct'),
        ('host', 'Host', 'struct'), ('host', 'HostConfig', 'struct'), ('host', 'Clock', 'trait'), ('host', 'ManualClock', 'struct'),
        ('harness', 'Harness', 'struct'),
        ('adapter', 'Device', 'trait'),
        ('transport', 'ModelTransport', 'trait'), ('transport', 'ModelRequest', 'struct'), ('transport', 'TransportEvent', 'enum'),
        ('contract', 'TriggerConfig', 'struct'), ('contract', 'TriggerState', 'struct'),
        ('contract::manage', 'Host', 'trait'),
        ('obs', 'Projection', 'struct'), ('obs', 'ObsEvent', 'struct'),
        ('triggers', 'Trigger', 'struct'), ('inference', 'Profile', 'struct'),
    ]
    key_out = []
    for modpath, tname, kind in key_types:
        candidates = []
        if modpath == 'lib':
            cand_files = ['lib.rs']
        else:
            cand_files = module_files.get(modpath, [])
            if not cand_files:
                cand_files = [rel for rel in src_files if '::'.join(file_module_parts(rel) or ()) == modpath]
        for rel in sorted(set(cand_files)):
            raw = src_files[rel]
            for idx, line in enumerate(raw.splitlines()):
                if re.search(r'^\s*pub\s+' + kind + r'\s+' + re.escape(tname) + r'\b', line):
                    doc, attrs = doc_and_attrs(raw.splitlines(), idx)
                    item = {'qualified': f'{modpath}::{tname}', 'kind': kind, 'file': 'kernel/src/' + rel, 'line': idx + 1, 'attrs': attrs, 'doc': doc}
                    if kind == 'struct':
                        methods = count_impl_methods(raw, tname)
                        item['pub_fn_count'] = len(methods)
                        item['pub_fn_sample'] = methods[:25]
                    candidates.append(item)
        key_out.append({'qualified': f'{modpath}::{tname}', 'kind': kind, 'module_gate': declared_map.get(modpath.split('::')[0], {}).get('cfg', []) if modpath != 'lib' else [], 'matches': candidates})
    data['public_api']['key_types'] = key_out

    # ---- files: top lists ----
    tests_dir = kernel / 'tests'
    test_files = []
    for p in sorted(tests_dir.rglob('*.rs')):
        rel = relposix(p, root)
        try:
            text = p.read_text(encoding='utf-8')
        except UnicodeDecodeError:
            continue
        test_files.append({'path': rel, 'bytes': len(text.encode('utf-8')), 'raw_lines': len(text.splitlines()), '_text': text, 'top_level': p.parent == tests_dir})
    integration_targets = sorted(t['path'][len('kernel/tests/'):-3] for t in test_files if t['top_level'])
    example_files = []
    example_targets = []
    examples_dir = kernel / 'examples'
    for p in sorted(examples_dir.glob('*.rs')):
        txt = p.read_text(encoding='utf-8')
        rec = {'path': relposix(p, root), 'bytes': len(txt.encode('utf-8')), 'raw_lines': len(txt.splitlines())}
        example_files.append(rec)
        example_targets.append({'name': p.stem, 'main': relposix(p, root), 'files': [relposix(p, root)], 'raw_lines': rec['raw_lines'], 'bytes': rec['bytes']})
    for d in sorted(x for x in examples_dir.iterdir() if x.is_dir()):
        main = d / 'main.rs'
        if not main.exists():
            continue
        rs = sorted(d.rglob('*.rs'))
        lines_sum = 0; bytes_sum = 0; flist = []
        for p in rs:
            txt = p.read_text(encoding='utf-8')
            rec = {'path': relposix(p, root), 'bytes': len(txt.encode('utf-8')), 'raw_lines': len(txt.splitlines())}
            example_files.append(rec); lines_sum += rec['raw_lines']; bytes_sum += rec['bytes']; flist.append(rec['path'])
        example_targets.append({'name': d.name, 'main': relposix(main, root), 'files': flist, 'raw_lines': lines_sum, 'bytes': bytes_sum})
    example_required = {e.get('name'): e.get('required-features', []) for e in cargo_toml.get('example', [])}
    examples_out = [{'name': t['name'], 'path': t['main'], 'files': t['files'], 'raw_lines': t['raw_lines'], 'bytes': t['bytes'], 'required_features': example_required.get(t['name'], [])} for t in example_targets]
    top30_src = sorted(file_metrics, key=lambda f: (-f['non_test_lines'], -f['raw_lines'], f['path']))[:30]
    top_src_raw = sorted(file_metrics, key=lambda f: (-f['raw_lines'], f['path']))[:30]
    top_tests = sorted(({'path': t['path'], 'raw_lines': t['raw_lines'], 'bytes': t['bytes']} for t in test_files if t['top_level']), key=lambda t: (-t['raw_lines'], t['path']))[:30]
    top_examples = sorted(({'path': e['path'], 'raw_lines': e['raw_lines'], 'bytes': e['bytes']} for e in example_files), key=lambda e: (-e['raw_lines'], e['path']))[:15]
    other_ext_styles = {}
    for prefix in ('browser/', 'desktop/', 'docs/'):
        subset = [f for f in files if f['path'].startswith(prefix) and f['lines'] is not None]
        other_ext_styles[prefix] = sorted(({'path': f['path'], 'raw_lines': f['lines'], 'bytes': f['bytes']} for f in subset), key=lambda x: (-x['raw_lines'], x['path']))[:15]
    inline_total_src = sum(f['inline_test_lines'] for f in file_metrics)
    data['files'] = {
        'bucket_totals': dict(sorted(buckets.items())),
        'src_file_count': len(file_metrics),
        'src_raw_lines': sum(f['raw_lines'] for f in file_metrics),
        'src_inline_test_lines': inline_total_src,
        'src_non_test_lines': sum(f['non_test_lines'] for f in file_metrics),
        'top30_src_by_non_test': top30_src,
        'top30_src_by_raw': top_src_raw,
        'top30_tests': top_tests,
        'top15_examples': top_examples,
        'top15_per_tree': other_ext_styles,
    }

    # ---- test targets / attributes / cfg ----
    test_attr_re = re.compile(r'#\s*\[\s*(?:tokio::)?test\b')
    ignore_re = re.compile(r'#\s*\[\s*ignore\b([^\]]*)\]')
    cfg_test_re = re.compile(r'#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]')
    def test_attr_counts(text):
        cleaned = strip_rust(text)
        attrs = len(test_attr_re.findall(cleaned))
        cfgt = len(cfg_test_re.findall(text))
        return attrs, cfgt
    test_attr_total = 0
    src_cfgtest_total = 0
    for f in file_metrics:
        raw = src_files[f['path'][len('kernel/src/'):]]
        a, c = test_attr_counts(raw)
        f['test_attrs'] = a
        test_attr_total += a
        src_cfgtest_total += c
    tests_attr_total = 0
    ignored = []
    tests_cfgtest = 0
    for t in test_files:
        a, c = test_attr_counts(t['_text'])
        t['test_attrs'] = a
        tests_attr_total += a
        tests_cfgtest += c
        tlines = t['_text'].splitlines()
        cleaned_lines = strip_rust(t['_text']).splitlines()
        for idx, line in enumerate(cleaned_lines):
            im = ignore_re.search(line)
            if im:
                fn_name = None
                for k in range(idx + 1, min(len(tlines), idx + 4)):
                    fm = re.search(r'\bfn\s+([A-Za-z_][A-Za-z0-9_]*)', tlines[k])
                    if fm:
                        fn_name = fm.group(1); break
                ignored.append({'path': t['path'], 'line': idx + 1, 'fn': fn_name, 'attr': (ignore_re.search(tlines[idx]) or im).group(0)})
    ignored_src = []
    for rel, raw in src_files.items():
        tlines = raw.splitlines()
        cleaned_lines = strip_rust(raw).splitlines()
        for idx, line in enumerate(cleaned_lines):
            im = ignore_re.search(line)
            if im:
                fn_name = None
                for k in range(idx + 1, min(len(tlines), idx + 4)):
                    fm = re.search(r'\bfn\s+([A-Za-z_][A-Za-z0-9_]*)', tlines[k])
                    if fm:
                        fn_name = fm.group(1); break
                ignored_src.append({'path': 'kernel/src/' + rel, 'line': idx + 1, 'fn': fn_name, 'attr': (ignore_re.search(tlines[idx]) or im).group(0)})
    def cfg_summary_for(texts):
        agg = {'attr_count': 0, 'features': Counter(), 'categories': Counter()}
        for txt in texts:
            c = count_cfg(txt.splitlines())
            agg['attr_count'] += c['attr_count']
            agg['features'].update(c['features'])
            agg['categories'].update(c['categories'])
        return {'attr_count': agg['attr_count'], 'features': dict(sorted(agg['features'].items())), 'categories': dict(sorted(agg['categories'].items()))}
    data['tests_and_cfg'] = {
        'integration_test_target_count': len(integration_targets),
        'integration_test_targets': integration_targets,
        'test_helper_files': len(test_files) - len(integration_targets),
        'example_count': len(examples_out),
        'bin_count': 1,
        'example_required_features': example_required,
        'test_attrs_in_tests': tests_attr_total,
        'test_attrs_in_src': test_attr_total,
        'cfg_test_attrs_in_tests': tests_cfgtest,
        'cfg_test_attrs_in_src': src_cfgtest_total,
        'ignored_tests_in_tests': len(ignored),
        'ignored_tests_in_src': len(ignored_src),
        'ignored_tests': ignored[:200],
        'ignored_tests_src': ignored_src[:100],
        'cfg_in_src': cfg_summary_for(list(src_files.values())),
        'cfg_in_tests': cfg_summary_for([t['_text'] for t in test_files]),
    }

    # ---- npm test / CI coverage ----
    scripts = pkg_json.get('scripts', {})
    seen_scripts = set()
    covered_tests = set()
    covered_examples = set()
    node_tests = []
    cargo_flags = []
    def expand_script(name):
        if name in seen_scripts or name not in scripts:
            return
        seen_scripts.add(name)
        cmd = scripts[name]
        for ref in re.findall(r'npm run ([A-Za-z0-9:_-]+)', cmd):
            expand_script(ref)
        for m in re.finditer(r'cargo (?:test|run|build|check)([^&|]*)', cmd):
            seg = m.group(1)
            cargo_flags.append((name, 'cargo ' + seg.split('&&')[0].strip()))
            for t in re.findall(r'--test\s+([A-Za-z0-9_-]+)', seg):
                covered_tests.add(t)
            for e in re.findall(r'--example\s+([A-Za-z0-9_-]+)', seg):
                covered_examples.add(e)
        for n in re.findall(r'node --test\s+([^&|]+)', cmd):
            node_tests.extend(n.split())
    expand_script('test')
    ci_text = (root / '.github' / 'workflows' / 'ci.yml').read_text(encoding='utf-8') if (root / '.github' / 'workflows' / 'ci.yml').exists() else ''
    ci_tests = set(re.findall(r'--test\s+([A-Za-z0-9_-]+)', ci_text))
    ci_examples = set(re.findall(r'--example\s+([A-Za-z0-9_-]+)', ci_text))
    rust_test_targets = set(integration_targets)
    npm_covered = sorted(covered_tests & rust_test_targets)
    npm_unknown = sorted(covered_tests - rust_test_targets)
    uncovered = sorted(rust_test_targets - covered_tests - ci_tests)
    ci_union_tests = sorted((covered_tests | ci_tests) & rust_test_targets)
    def cfg_presence(texts):
        res = {}
        for label, pat in (('windows', r'#\s*\[\s*cfg\([^\]]*\bwindows\b'), ('unix', r'#\s*\[\s*cfg\([^\]]*\bunix\b'), ('target_os_linux', r'target_os\s*=\s*"linux"'), ('target_os_macos', r'target_os\s*=\s*"macos"'), ('feature_gate', r'feature\s*=\s*"')):
            hits = sorted([p for p, t in texts if re.search(pat, t)])
            res[label] = {'target_count': len(hits) if label in ('windows', 'unix', 'feature_gate') else len(hits), 'files': hits[:200]}
        return res
    top_tests_texts = [(t['path'], t['_text']) for t in test_files if t['top_level']]
    all_tests_texts = [(t['path'], t['_text']) for t in test_files]
    data['tests_and_cfg']['test_target_cfg_presence'] = cfg_presence(top_tests_texts)
    data['tests_and_cfg']['all_test_files_cfg_presence'] = {k: {'file_count': v['target_count']} for k, v in cfg_presence(all_tests_texts).items()}
    src_cfg_presence = {label: sorted([r for r, t in src_files.items() if re.search(pat, t)]) for label, pat in (('windows', r'#\s*\[\s*cfg\([^\]]*\bwindows\b'), ('unix', r'#\s*\[\s*cfg\([^\]]*\bunix\b'))}
    data['tests_and_cfg']['src_cfg_presence'] = {k: {'file_count': len(v), 'files': v[:120]} for k, v in src_cfg_presence.items()}

    data['tests_and_cfg']['npm_test'] = {
        'scripts_seen': sorted(seen_scripts),
        'cargo_invocations': cargo_flags,
        'test_targets_referenced': sorted(covered_tests),
        'unknown_test_targets': npm_unknown,
        'lib_included': any('--lib' in s for _, s in cargo_flags),
        'example_targets_run': sorted(covered_examples),
        'node_tests': sorted(set(node_tests)),
        'covered_rust_test_targets': len(npm_covered),
        'uncovered_rust_test_targets_count': len(uncovered),
        'uncovered_rust_test_targets': uncovered,
    }
    data['tests_and_cfg']['ci'] = {
        'runner': 'windows-latest' if 'runs-on: windows-latest' in ci_text else 'unknown',
        'explicit_test_targets': sorted(ci_tests),
        'explicit_example_targets': sorted(ci_examples),
        'union_with_npm_test_targets': len(ci_union_tests),
        'union_targets': ci_union_tests,
        'still_uncovered_after_ci_count': len(set(integration_targets) - set(ci_union_tests)),
    }

    # ---- feature matrix static data ----
    module_gate_eval = []
    for d in declared:
        module_gate_eval.append({'name': d['name'], 'cfg': d.get('cfg', []), 'line': d.get('line')})
    feat_gate_files = Counter()
    feat_gate_by_module = defaultdict(Counter)
    for rel, raw in src_files.items():
        c = count_cfg(raw.splitlines())
        for fname, cnt in c['features'].items():
            parts = file_module_parts(rel)
            feat_gate_by_module[fname][parts[0] if parts else '(root)'] += cnt
    data['features'] = {
        'declared': features,
        'expansion': {k: expand_features(features, k) for k in features},
        'default': features.get('default', []),
        'cfg_feature_gates_by_feature': {k: dict(sorted(v.items(), key=lambda kv: (-kv[1], kv[0]))) for k, v in sorted(feat_gate_by_module.items())},
        'module_declarations': module_gate_eval,
    }

    # strip _text fields before serialization
    def strip_private(obj):
        if isinstance(obj, dict):
            return {k: strip_private(v) for k, v in obj.items() if not k.startswith('_')}
        if isinstance(obj, list):
            return [strip_private(x) for x in obj]
        if isinstance(obj, Counter):
            return dict(obj)
        return obj
    data = strip_private(data)
    out_text = json.dumps(data, ensure_ascii=False, indent=2, default=str)
    if args.out:
        Path(args.out).write_text(out_text + '\n', encoding='utf-8')
        print(f'wrote {args.out} ({len(out_text)} bytes)')
    else:
        print(out_text)
    print('summary:', json.dumps({
        'commit': data['git']['commit'],
        'top_modules': len(declared),
        'src_rs_files': data['files']['src_file_count'],
        'src_raw_lines': data['files']['src_raw_lines'],
        'src_inline_test_lines_est': data['files']['src_inline_test_lines'],
        'src_non_test_lines': data['files']['src_non_test_lines'],
        'test_targets': data['tests_and_cfg']['integration_test_target_count'],
        'examples': data['tests_and_cfg']['example_count'],
        'edges': data['dependencies']['edge_count'],
        'sccs_gt1': len(data['dependencies']['sccs']),
        'bidirectional_pairs': len(data['dependencies']['bidirectional']),
        'npm_covered_test_targets': data['tests_and_cfg']['npm_test']['covered_rust_test_targets'],
        'ci_union_test_targets': data['tests_and_cfg']['ci']['union_with_npm_test_targets'],
        'ignored_tests_tests': data['tests_and_cfg']['ignored_tests_in_tests'],
    }, ensure_ascii=False), file=sys.stderr)


if __name__ == '__main__':
    main()
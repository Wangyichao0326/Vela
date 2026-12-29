#!/usr/bin/env node
'use strict';

/**
 * 生成 @vela-ai-agent/vela 的 npm 发布目录（1 个主包 + 若干平台二进制子包）。
 *
 * 用法：
 *   node scripts/package-npm.mjs                 # 生成目录到 dist/npm/，并把当前机器平台的二进制放进去
 *   node scripts/package-npm.mjs --pack          # 额外对每个包执行 npm pack，产出 .tgz 到 dist/npm-tarballs/
 *   node scripts/package-npm.mjs --require-all   # 严格要求全部 5 个平台二进制都已就绪（CI 正式发布用）
 *   node scripts/package-npm.mjs --version 0.1.0 # 覆盖版本号（默认读 Cargo.toml workspace.package.version）
 *
 * 二进制来源（按优先级）：
 *   1. dist/npm-staging/<platform-arch>/vela[.exe]  （推荐：build-linux-musl.sh / CI 各平台产物都放这里）
 *   2. 若当前平台恰好是运行本脚本的机器，且 staging 缺失，回退到 target/release/vela-tui
 *
 * 发布顺序提醒：npm publish 时先发布所有 @vela-ai-agent/vela-<platform>-<arch> 子包，最后发布主包 @vela-ai-agent/vela。
 */

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(SCRIPT_DIR, '..');
const SCOPE = '@vela-ai-agent';
const MAIN_PKG = `${SCOPE}/vela`;
const REPO_URL = 'https://github.com/Wangyichao0326/Vela';

// npm 的 os/cpu 命名与 Rust target 三元组的映射
const TARGETS = [
  { suffix: 'darwin-arm64', os: 'darwin', cpu: 'arm64', triple: 'aarch64-apple-darwin', exe: 'vela' },
  { suffix: 'darwin-x64', os: 'darwin', cpu: 'x64', triple: 'x86_64-apple-darwin', exe: 'vela' },
  { suffix: 'linux-x64', os: 'linux', cpu: 'x64', triple: 'x86_64-unknown-linux-musl', exe: 'vela' },
  { suffix: 'linux-arm64', os: 'linux', cpu: 'arm64', triple: 'aarch64-unknown-linux-musl', exe: 'vela' },
  { suffix: 'win32-x64', os: 'win32', cpu: 'x64', triple: 'x86_64-pc-windows-msvc', exe: 'vela.exe' },
];

function parseArgs(argv) {
  const opts = { pack: false, requireAll: false, version: '' };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--pack') opts.pack = true;
    else if (arg === '--require-all') opts.requireAll = true;
    else if (arg === '--version') {
      opts.version = argv[i + 1] || '';
      i += 1;
    } else if (arg.startsWith('--version=')) {
      opts.version = arg.slice('--version='.length);
    } else if (arg === '-h' || arg === '--help') {
      console.log('Usage: node scripts/package-npm.mjs [--pack] [--require-all] [--version X.Y.Z]');
      process.exit(0);
    } else {
      throw new Error(`未知参数: ${arg}`);
    }
  }
  if (opts.version && !/^\d+\.\d+\.\d+([-+][0-9A-Za-z.-]+)?$/.test(opts.version)) {
    throw new Error(`非法 semver 版本号: ${opts.version}`);
  }
  return opts;
}

// 从根 Cargo.toml [workspace.package] 读取版本号，保证 npm 包与 Rust 产物版本一致
function readWorkspaceVersion() {
  const toml = fs.readFileSync(path.join(ROOT, 'Cargo.toml'), 'utf8');
  const section = toml.split(/^\[workspace\.package\]/m)[1];
  if (!section) throw new Error('Cargo.toml 中找不到 [workspace.package]');
  const body = section.split(/^\[/m)[0];
  const match = body.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) throw new Error('[workspace.package] 中找不到 version');
  return match[1];
}

// npm 详情页是独立页面，必须把图片和仓库内相对链接改写成 GitHub 绝对 URL
function rewriteReadmeLinks(markdown) {
  const rawBase = `${REPO_URL.replace('https://github.com', 'https://raw.githubusercontent.com')}/main`;
  const blobBase = `${REPO_URL}/blob/main`;
  return markdown
    .replaceAll('https://github.com/your-org/Vela.git', `${REPO_URL}.git`)
    .replaceAll('src="doc/assets/', `src="${rawBase}/doc/assets/`)
    .replaceAll('](doc/assets/', `](${rawBase}/doc/assets/`)
    .replaceAll('](README.zh.md)', `](${blobBase}/README.zh.md)`)
    .replaceAll('](./LICENSE)', `](${REPO_URL}/blob/main/LICENSE)`)
    .replaceAll('](LICENSE)', `](${REPO_URL}/blob/main/LICENSE)`)
    .replaceAll('](core/', `](${blobBase}/core/`)
    .replaceAll('](tui/', `](${blobBase}/tui/`)
    .replaceAll('](doc/', `](${blobBase}/doc/`);
}

function findBinary(t, currentSuffix) {
  const exeName = t.exe;
  const staged = path.join(ROOT, 'dist', 'npm-staging', t.suffix, exeName);
  if (fs.existsSync(staged)) return staged;

  if (t.suffix === currentSuffix) {
    const tripleBuilt = path.join(ROOT, 'target', t.triple, 'release', t.triple.includes('windows') ? 'vela-tui.exe' : 'vela-tui');
    if (fs.existsSync(tripleBuilt)) return tripleBuilt;
    const defaultBuilt = path.join(ROOT, 'target', 'release', exeName === 'vela.exe' ? 'vela-tui.exe' : 'vela-tui');
    if (fs.existsSync(defaultBuilt)) return defaultBuilt;
  }
  return null;
}

function writeJson(filePath, data) {
  fs.writeFileSync(filePath, `${JSON.stringify(data, null, 2)}\n`);
}

function copyLicenseAndChmod(srcDir) {
  fs.copyFileSync(path.join(ROOT, 'LICENSE'), path.join(srcDir, 'LICENSE'));
}

// 启动器：直接 spawn 平台子包里的原生二进制（不经过 shell / .cmd），保证 TUI 信号与退出码透传
function launcherJs() {
  return `#!/usr/bin/env node
'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');

const suffix = \`\${process.platform}-\${process.arch}\`;
const scope = '${SCOPE}';
const pkgName = \`\${scope}/vela-\${suffix}\`;
const exeName = process.platform === 'win32' ? 'vela.exe' : 'vela';

function findBinary() {
  try {
    const pkgJson = require.resolve(\`\${pkgName}/package.json\`);
    return path.join(path.dirname(pkgJson), 'bin', exeName);
  } catch {}

  // 未走 npm 安装时的本地回退（兼容 dist/npm/vela/bin 等嵌套位置）
  const devName = process.platform === 'win32' ? 'vela-tui.exe' : 'vela-tui';
  for (const depth of [4, 5, 3]) {
    const segs = Array(depth).fill('..');
    for (const base of ['release', path.join('x86_64-unknown-linux-musl', 'release')]) {
      const candidate = path.resolve(__dirname, ...segs, 'target', base, devName);
      if (fs.existsSync(candidate)) return candidate;
    }
  }
  return null;
}

const bin = findBinary();
if (!bin || !fs.existsSync(bin)) {
  console.error(
    \`[vela] Native binary package \${pkgName} for \${suffix} was not found.\n\` +
    'Make sure optional dependencies were not skipped (--no-optional / --omit=optional) and reinstall @vela-ai-agent/vela.'
  );
  process.exit(1);
}

const child = spawn(bin, process.argv.slice(2), { stdio: 'inherit', windowsHide: false });

for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(sig, () => {
    if (child.exitCode === null && child.signalCode === null) child.kill(sig);
  });
}

child.on('error', (err) => {
  console.error(\`[vela] Failed to launch: \${err.message}\`);
  process.exit(1);
});

child.on('exit', (code, signal) => {
  if (signal) {
    process.removeAllListeners(signal);
    process.kill(process.pid, signal);
  } else {
    process.exit(code ?? 1);
  }
});
`;
}

// POSIX 安装后用相对软链把 bin/vela.js 指向平台原生二进制，避免常驻 node 外壳进程。
// Windows、--ignore-scripts 或缺失可选依赖时保持静默跳过，仍回退到 bin/vela.js 启动器。
function postinstallJs() {
  return `#!/usr/bin/env node
'use strict';

if (process.platform === 'win32') process.exit(0);

const fs = require('node:fs');
const path = require('node:path');

const suffix = \`\${process.platform}-\${process.arch}\`;
const pkgName = \`${SCOPE}/vela-\${suffix}\`;
const exeName = 'vela';

function resolveInstalledBinary() {
  try {
    const pkgJson = require.resolve(\`\${pkgName}/package.json\`);
    return path.join(path.dirname(pkgJson), 'bin', exeName);
  } catch {
    return null;
  }
}

try {
  const targetBin = resolveInstalledBinary();
  if (!targetBin || !fs.existsSync(targetBin)) process.exit(0);

  const binDir = __dirname;
  const launcherPath = path.join(binDir, 'vela.js');
  const relTarget = path.relative(binDir, targetBin);

  try {
    fs.chmodSync(targetBin, 0o755);
  } catch {}

  try {
    const stat = fs.lstatSync(launcherPath);
    if (stat.isSymbolicLink() && fs.readlinkSync(launcherPath) === relTarget) {
      process.exit(0);
    }
  } catch {}

  const tmpPath = path.join(binDir, \`.vela.js.\${process.pid}.tmp\`);
  try {
    fs.symlinkSync(relTarget, tmpPath);
    fs.renameSync(tmpPath, launcherPath);
  } catch (err) {
    try {
      fs.unlinkSync(tmpPath);
    } catch {}
    throw err;
  }
} catch {
  // 链接失败时保留原有 JS 启动器，绝不阻塞 npm install
}
`;
}

function buildSubpackage(outRoot, version, t, binPath) {
  const pkgName = `${SCOPE}/vela-${t.suffix}`;
  const pkgDir = path.join(outRoot, `vela-${t.suffix}`);
  const binDir = path.join(pkgDir, 'bin');
  fs.mkdirSync(binDir, { recursive: true });

  const dest = path.join(binDir, t.exe);
  fs.copyFileSync(binPath, dest);
  fs.chmodSync(dest, 0o755);
  copyLicenseAndChmod(pkgDir);

  writeJson(path.join(pkgDir, 'package.json'), {
    name: pkgName,
    version,
    description: `Vela native binary for ${t.os}-${t.cpu} (npm package @vela-ai-agent/vela)`,
    license: 'MIT',
    repository: { type: 'git', url: `git+${REPO_URL}.git` },
    homepage: `${REPO_URL}#readme`,
    os: [t.os],
    cpu: [t.cpu],
    files: ['bin', 'LICENSE'],
    publishConfig: { access: 'public' },
  });
  return pkgName;
}

function buildMainPackage(outRoot, version, available) {
  const pkgDir = path.join(outRoot, 'vela');
  const binDir = path.join(pkgDir, 'bin');
  fs.mkdirSync(binDir, { recursive: true });

  const launcherPath = path.join(binDir, 'vela.js');
  fs.writeFileSync(launcherPath, launcherJs(), { mode: 0o755 });
  fs.chmodSync(launcherPath, 0o755);
  const postinstallPath = path.join(binDir, 'postinstall.js');
  fs.writeFileSync(postinstallPath, postinstallJs(), { mode: 0o644 });
  fs.chmodSync(postinstallPath, 0o644);
  copyLicenseAndChmod(pkgDir);

  const readme = rewriteReadmeLinks(fs.readFileSync(path.join(ROOT, 'README.md'), 'utf8'));
  fs.writeFileSync(path.join(pkgDir, 'README.md'), readme);

  const optionalDependencies = {};
  for (const t of TARGETS) {
    optionalDependencies[`${SCOPE}/vela-${t.suffix}`] = version;
  }

  writeJson(path.join(pkgDir, 'package.json'), {
    name: MAIN_PKG,
    version,
    description: 'Vela — an AI agent built with Rust, pursuing simplicity and elegance',
    license: 'MIT',
    repository: { type: 'git', url: `git+${REPO_URL}.git` },
    homepage: `${REPO_URL}#readme`,
    keywords: ['ai', 'agent', 'cli', 'tui', 'rust', 'llm'],
    bin: { vela: 'bin/vela.js' },
    scripts: { postinstall: 'node bin/postinstall.js' },
    files: ['bin', 'README.md', 'LICENSE'],
    engines: { node: '>=18' },
    publishConfig: { access: 'public' },
    optionalDependencies,
  });

  console.log(`  主包: ${MAIN_PKG}@${version}（${available.length}/${TARGETS.length} 个平台二进制已就绪）`);
  return pkgDir;
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const version = opts.version || readWorkspaceVersion();
  const currentSuffix = `${process.platform}-${process.arch}`;

  const outRoot = path.join(ROOT, 'dist', 'npm');
  fs.rmSync(outRoot, { recursive: true, force: true });
  fs.mkdirSync(outRoot, { recursive: true });

  console.log(`生成 npm 包 (版本 ${version}) -> ${outRoot}`);
  const available = [];
  const missing = [];

  for (const t of TARGETS) {
    const bin = findBinary(t, currentSuffix);
    if (bin) {
      buildSubpackage(outRoot, version, t, bin);
      available.push(t.suffix);
      console.log(`  子包: ${SCOPE}/vela-${t.suffix}  <- ${path.relative(ROOT, bin)}`);
    } else {
      missing.push(t.suffix);
    }
  }

  if (opts.requireAll && missing.length > 0) {
    throw new Error(`缺少平台二进制（--require-all 已开启）: ${missing.join(', ')}\n` +
      '请先在对应平台构建，并放到 dist/npm-staging/<suffix>/vela[.exe]。');
  }

  const mainDir = buildMainPackage(outRoot, version, available);
  if (missing.length > 0) {
    console.log(`注意：以下平台暂未找到二进制，未生成本地子包目录（主包 optionalDependencies 仍声明全部 5 个）：\n  ${missing.join(', ')}`);
  }

  if (opts.pack) {
    const tgzDir = path.join(ROOT, 'dist', 'npm-tarballs');
    fs.rmSync(tgzDir, { recursive: true, force: true });
    fs.mkdirSync(tgzDir, { recursive: true });
    const subDirs = fs.readdirSync(outRoot)
      .map((name) => path.join(outRoot, name))
      .filter((dir) => fs.statSync(dir).isDirectory())
      .sort((a, b) => (path.basename(a) === 'vela' ? 1 : path.basename(b) === 'vela' ? -1 : a.localeCompare(b)));
    for (const dir of subDirs) {
      execFileSync('npm', ['pack', '--pack-destination', tgzDir], { cwd: dir, stdio: 'inherit' });
    }
    console.log(`\n已打包 .tgz 到 ${tgzDir}（子包已排在主包 ${path.basename(mainDir)} 之前）`);
  }
}

try {
  main();
} catch (err) {
  console.error(`错误: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
}

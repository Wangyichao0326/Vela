#!/usr/bin/env node
'use strict';

/**
 * 按正确顺序发布 dist/npm/ 下的包（先发平台子包、等子包文件可下载后，再发主包）。
 *
 * 认证策略（按优先级）：
 *   1. GitHub Actions Trusted Publishing（OIDC）：不设置 NODE_AUTH_TOKEN 时，npm >= 11.5.1 自动用
 *      id-token: write 换包级 token 发布。适合已在 npmjs.com 配好 Trusted Publisher 的包。
 *   2. NPM_TOKEN（可选兜底）：若设置了环境变量 NPM_TOKEN，且某个包通过 OIDC 发布失败（例如该包尚未
 *      首次发布、无法在网页预先绑定 Trusted Publisher），自动用 NPM_TOKEN 重试该包。
 *
 * 用法：
 *   node scripts/publish-npm.mjs                 # 正常发布 dist/npm/ 下所有包
 *   node scripts/publish-npm.mjs --dry-run       # 只演练不上传
 *
 * 幂等：若某包的 name@version 已在 registry 存在且 tarball 可下载，直接跳过，允许安全重跑。
 */

import fs from 'node:fs';
import path from 'node:path';
import https from 'node:https';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(SCRIPT_DIR, '..');
const NPM_DIR = path.join(ROOT, 'dist', 'npm');
const REGISTRY = 'https://registry.npmjs.org';

function httpsStatus(url) {
  return new Promise((resolve) => {
    const req = https.get(url, { headers: { Accept: 'application/vnd.npm.install-v1+json' } }, (res) => {
      res.resume();
      resolve(res.statusCode || 0);
    });
    req.on('error', () => resolve(0));
    req.setTimeout(10000, () => {
      req.destroy();
      resolve(0);
    });
  });
}

async function isVersionLive(name, version, attempts = 1, delayMs = 15000) {
  const encoded = name.replace('/', '%2f');
  for (let i = 0; i < attempts; i += 1) {
    const metaStatus = await httpsStatus(`${REGISTRY}/${encoded}`);
    if (metaStatus === 200) {
      // 再检查具体版本的 tarball 是否已真正生成并可下载（刚发布的新包会有几分钟后台处理期）
      const tarballUrl = `${REGISTRY}/${name}/-/${name.split('/')[1]}-${version}.tgz`;
      const tgzStatus = await httpsStatus(tarballUrl);
      if (tgzStatus === 200) return true;
      console.log(`  ${name}@${version} 元数据已存在，但 tarball 尚未就绪 (HTTP ${tgzStatus})`);
    }
    if (i + 1 < attempts) {
      await new Promise((r) => setTimeout(r, delayMs));
    }
  }
  return false;
}

// mode = 'oidc' | 'token' | 'dry-run'
function runPublish(dir, mode, npmToken = '') {
  const args = ['publish', dir, '--access', 'public', '--registry', REGISTRY];
  if (mode === 'dry-run') args.push('--dry-run');

  const env = { ...process.env };
  const localRc = path.join(dir, '.npmrc');

  if (mode === 'token') {
    // npm 只有在 .npmrc 存在 ${NPM_TOKEN} 占位时才会读取环境变量 token；
    // 用独立的 userconfig 文件，绝不污染仓库目录或全局 ~/.npmrc。
    const tokenRc = path.join(ROOT, 'dist', '.npmrc-publish');
    fs.writeFileSync(tokenRc, `//registry.npmjs.org/:_authToken=${npmToken}\n`);
    fs.chmodSync(tokenRc, 0o600);
    env.NPM_CONFIG_USERCONFIG = tokenRc;
    env.NODE_AUTH_TOKEN = npmToken;
  } else {
    // OIDC 模式：清掉环境变量里的 token 引用，让 npm >= 11.5.1 自动走 id-token 交换
    delete env.NODE_AUTH_TOKEN;
    delete env.NPM_TOKEN;
    if (fs.existsSync(localRc)) fs.rmSync(localRc);
  }

  const res = spawnSync('npm', args, { encoding: 'utf8', env });
  const out = `${res.stdout || ''}\n${res.stderr || ''}`;
  process.stdout.write(out);
  return { ok: res.status === 0, output: out };
}

async function publishOne(entry, dryRun, npmToken) {
  const dir = path.join(NPM_DIR, entry.dirName);
  const { name, version } = entry.pkg;

  if (await isVersionLive(name, version)) {
    console.log(`跳过 ${name}@${version}（已存在于 registry 且 tarball 可下载）`);
    return;
  }

  if (dryRun) {
    console.log(`[dry-run] 将发布 ${name}@${version}`);
    runPublish(dir, 'dry-run');
    return;
  }

  console.log(`发布 ${name}@${version} ...`);
  // 若显式提供了 NPM_TOKEN 且未开启 OIDC（例如非 GitHub 环境或本地执行），直接用 token；
  // 在 GitHub Actions 中默认优先走 OIDC（已配置 Trusted Publisher 的包），OIDC 失败再用 NPM_TOKEN 兜底。
  let res;
  const inGithubActions = process.env.GITHUB_ACTIONS === 'true';
  if (npmToken && !inGithubActions) {
    res = runPublish(dir, 'token', npmToken);
  } else {
    res = runPublish(dir, 'oidc');
    if (!res.ok && npmToken) {
      console.log(`OIDC 发布未通过（包可能尚未配置 Trusted Publisher），改用 NPM_TOKEN 重试 ${name}@${version} ...`);
      res = runPublish(dir, 'token', npmToken);
    }
  }

  // 清理 token 模式下写入的临时凭证文件，避免留在磁盘
  const tokenRc = path.join(ROOT, 'dist', '.npmrc-publish');
  if (fs.existsSync(tokenRc)) fs.rmSync(tokenRc);

  if (!res.ok) {
    if (/EOTP|one-time pass/i.test(res.output)) {
      console.error('提示：NPM_TOKEN 对应的令牌未开启 "Bypass 2FA"（或包开启了强制交互验证），CI 无法在非交互环境下通过 OTP。');
    }
    throw new Error(`发布失败: ${name}@${version}`);
  }

  // 发布成功后，确保 tarball 真正可下载，再发依赖它的主包（避免主包上线时子包还是 404）
  console.log(`  等待 ${name}@${version} tarball 在 registry 上就绪 ...`);
  const live = await isVersionLive(name, version, 40, 15000);
  if (!live && entry.kind !== 'main') {
    console.warn(`  警告：${name}@${version} 10 分钟内 tarball 未公开（可能卡在 staged publishing 待审批区）。`);
    console.warn(`  请前往 https://www.npmjs.com/staged-packages 手动 Approve 后重跑本脚本（已发布的会自动跳过）。`);
    throw new Error(`子包 ${name}@${version} 尚未公开可下载，中止发布主包以防用户装到残缺包`);
  }
}

async function main() {
  const dryRun = process.argv.includes('--dry-run');
  const npmToken = (process.env.NPM_TOKEN || '').trim();

  if (!fs.existsSync(NPM_DIR)) {
    throw new Error(`找不到打包目录 ${NPM_DIR}，请先运行 node scripts/package-npm.mjs`);
  }

  const dirs = fs.readdirSync(NPM_DIR)
    .map((name) => path.join(NPM_DIR, name))
    .filter((dir) => fs.statSync(dir).isDirectory());

  const subs = [];
  const mains = [];
  for (const dir of dirs) {
    const pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
    const entry = { dirName: path.basename(dir), pkg, kind: pkg.optionalDependencies ? 'main' : 'sub' };
    (entry.kind === 'main' ? mains : subs).push(entry);
  }

  // 子包全部成功发布且可下载后，才发布主包
  for (const entry of subs) {
    await publishOne(entry, dryRun, npmToken);
  }
  for (const entry of mains) {
    await publishOne(entry, dryRun, npmToken);
  }

  console.log('\n所有 npm 包发布流程执行完毕。');
}

main().catch((err) => {
  console.error(`发布中断: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});

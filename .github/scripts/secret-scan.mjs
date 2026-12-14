#!/usr/bin/env node
// Scans files tracked by git for credential-shaped strings. No dependencies.
//   node .github/scripts/secret-scan.mjs              scan the working tree's tracked files
//   node .github/scripts/secret-scan.mjs --self-test  prove each rule fires on a made-up value
// Known false positives go in .github/secret-scan-allowlist.txt (see the header there).
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, statSync } from "node:fs";

const MAX_BYTES = 2 * 1024 * 1024;
const ALLOWLIST = ".github/secret-scan-allowlist.txt";

const RULES = [
  { id: "aws-access-key", re: /\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/ },
  { id: "github-token", re: /\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})\b/ },
  { id: "anthropic-key", re: /\bsk-ant-[A-Za-z0-9_-]{20,}/ },
  { id: "openai-key", re: /\bsk-(?:proj-)?[A-Za-z0-9_-]{32,}/ },
  { id: "private-key-block", re: /-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----/ },
  { id: "url-with-password", re: /\b[a-z][a-z0-9+.-]*:\/\/[^\s:\/@'"<>]+:[^\s\/@'"<>]{3,}@[^\s\/'"<>]+/i },
];

function loadAllowlist() {
  if (!existsSync(ALLOWLIST)) return [];
  return readFileSync(ALLOWLIST, "utf8")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("#"))
    .map((line) => {
      const [path, rule = "*"] = line.split(/\s+/);
      return { path, rule };
    });
}

export function scanText(text) {
  const hits = [];
  text.split(/\r?\n/).forEach((line, index) => {
    for (const rule of RULES) {
      const match = rule.re.exec(line);
      if (match) hits.push({ line: index + 1, rule: rule.id, preview: match[0].slice(0, 4) + "..." });
    }
  });
  return hits;
}

function scanTree() {
  const files = execFileSync("git", ["ls-files", "-z"], { encoding: "utf8", maxBuffer: 1 << 28 })
    .split("\0")
    .filter(Boolean);
  const allow = loadAllowlist();
  const findings = [];
  for (const file of files) {
    let size;
    try {
      size = statSync(file).size;
    } catch {
      continue;
    }
    if (size > MAX_BYTES) continue;
    const buffer = readFileSync(file);
    if (buffer.includes(0)) continue;
    for (const hit of scanText(buffer.toString("utf8"))) {
      const allowed = allow.some((entry) => entry.path === file && (entry.rule === "*" || entry.rule === hit.rule));
      if (!allowed) findings.push({ file, ...hit });
    }
  }
  return { count: files.length, findings };
}

function selfTest() {
  const pad = (char, n) => char.repeat(n);
  const samples = {
    "aws-access-key": "AK" + "IA" + pad("A", 16),
    "github-token": "gh" + "p_" + pad("a", 36),
    "anthropic-key": "sk" + "-ant-" + pad("a", 24),
    "openai-key": "sk" + "-" + pad("a", 40),
    "private-key-block": "-----BEGIN " + "RSA PRIVATE KEY-----",
    "url-with-password": "https" + "://user:" + "hunter22@example.test/path",
  };
  let failed = false;
  for (const rule of RULES) {
    const rules = scanText(samples[rule.id]).map((hit) => hit.rule);
    const ok = rules.includes(rule.id);
    console.log(`${ok ? "ok  " : "FAIL"} ${rule.id}`);
    if (!ok) failed = true;
  }
  const clean = scanText("const url = 'https://example.test/path'; let key = 'sk-short';");
  if (clean.length) {
    console.log("FAIL clean text was flagged");
    failed = true;
  }
  process.exit(failed ? 1 : 0);
}

if (process.argv.includes("--self-test")) selfTest();

const { count, findings } = scanTree();
if (findings.length) {
  console.error(`Secret scan found ${findings.length} credential-shaped string(s):`);
  for (const f of findings) console.error(`  ${f.file}:${f.line}  [${f.rule}]  starts with ${f.preview}`);
  console.error(`If one is a known false positive, add "<path> <rule-id>" to ${ALLOWLIST}.`);
  process.exit(1);
}
console.log(`Secret scan clean: ${count} tracked files checked.`);

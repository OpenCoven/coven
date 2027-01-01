const COVEN_CLI_PACKAGE_FLAGS = new Set(['-p', '--package']);

export const QUALIFICATION_SELECTOR_CONTRACTS = [
  {
    path: 'docs/development/dev-verification.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib installed_claude_scoped -- --ignored --nocapture'
    ],
    preservedBuildCommands: [
      'cargo build --release --locked -p coven-cli --bin coven'
    ]
  },
  {
    path: 'docs/development/native-workspace.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib measure_native_conversation_frames -- --ignored --nocapture'
    ],
    preservedBuildCommands: [
      'cargo build --locked -p coven-cli --bin coven'
    ]
  },
  {
    path: 'crates/coven-mobile-apple/README.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib -- mobile_memory::transport:: mobile_memory::gateway::transport_tests::'
    ]
  },
  {
    path: 'crates/coven-cli/src/mobile_memory/RECOVERY.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib mobile_memory::recovery'
    ]
  },
  {
    path: 'crates/coven-cli/src/mobile_memory/TRUSTED-DEVICE-INTRODUCTION.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib mobile_memory::owner_policy',
      'cargo test --locked -p coven-cli --lib mobile_memory::introduction'
    ]
  },
  {
    path: 'crates/coven-cli/src/mobile_memory/ATTESTATION.md',
    requiredCommands: [
      'cargo test --locked -p coven-cli --lib mobile_memory::attestation'
    ]
  }
];

export const INSTALLED_CLAUDE_QUALIFICATION_CONTRACT = {
  path: 'docs/development/dev-verification.md',
  heading: '## Qualifying an installed Claude Code version on macOS',
  requiredCommand:
    'cargo test --locked -p coven-cli --lib installed_claude_scoped -- --ignored --nocapture',
  expectedPassSummary: 'test result: ok. 2 passed; 0 failed;'
};

/**
 * Extract fenced shell code blocks (`bash` or `sh`) from a Markdown document.
 * Handles both LF and CRLF line endings.
 */
export function extractFencedShellBlocks(markdown) {
  const blocks = [];
  const lines = markdown.replace(/\r\n/g, '\n').split('\n');
  let activeFence = null;
  let buffer = [];

  for (const line of lines) {
    if (activeFence === null) {
      const open = line.match(/^(\s*)(`{3,})\s*(bash|sh)\s*$/i);
      if (open) {
        activeFence = open[2];
        buffer = [];
      }
      continue;
    }

    const close = line.match(/^\s*(`{3,})\s*$/);
    if (close && close[1].length >= activeFence.length) {
      blocks.push(buffer.join('\n'));
      activeFence = null;
      buffer = [];
      continue;
    }

    buffer.push(line);
  }

  return blocks;
}

/**
 * Normalize logical shell commands inside a shell block:
 * - joins backslash line continuations
 * - trims outer whitespace
 * - drops blank lines and full-line comments
 */
export function extractLogicalShellLines(shellBlock) {
  const rawLines = shellBlock.replace(/\r\n/g, '\n').split('\n');
  const logical = [];
  let pending = '';

  for (const rawLine of rawLines) {
    const trimmed = rawLine.trim();
    if (!pending && (!trimmed || trimmed.startsWith('#'))) {
      continue;
    }

    if (trimmed.endsWith('\\')) {
      pending += `${trimmed.slice(0, -1).trim()} `;
      continue;
    }

    const combined = `${pending}${trimmed}`.replace(/\s+/g, ' ').trim();
    pending = '';
    if (combined && !combined.startsWith('#')) {
      logical.push(combined);
    }
  }

  if (pending.trim()) {
    logical.push(pending.replace(/\s+/g, ' ').trim());
  }

  return logical;
}

/**
 * Strip a trailing pipeline stage (e.g. `| tee "$scratch/result"`) so command
 * matching checks the exact `cargo` invocation cleanly.
 */
export function stripShellPipeline(commandLine) {
  return commandLine.split(/\s+\|\s+/)[0].trim();
}

/**
 * Check whether a single shell command line invokes `cargo test` targeting the
 * `coven-cli` package's `coven` binary target (`--bin coven` or `--bin=coven`),
 * which runs zero library unit tests after the binary split.
 */
export function isStaleCovenBinTestCommand(commandLine) {
  const beforePipe = stripShellPipeline(commandLine);
  const words = beforePipe.split(/\s+/).filter(Boolean);
  const cargoIndex = words.indexOf('cargo');
  if (cargoIndex === -1 || words[cargoIndex + 1] !== 'test') {
    return false;
  }

  const cargoArgs = [];
  for (let i = cargoIndex + 2; i < words.length; i += 1) {
    if (words[i] === '--') {
      break;
    }
    cargoArgs.push(words[i]);
  }

  let targetsCovenCli = false;
  let targetsCovenBin = false;

  for (let i = 0; i < cargoArgs.length; i += 1) {
    const arg = cargoArgs[i];
    if (COVEN_CLI_PACKAGE_FLAGS.has(arg) && cargoArgs[i + 1] === 'coven-cli') {
      targetsCovenCli = true;
      i += 1;
    } else if (arg === '-pcoven-cli' || arg === '--package=coven-cli') {
      targetsCovenCli = true;
    } else if (arg === '--bin' && cargoArgs[i + 1] === 'coven') {
      targetsCovenBin = true;
      i += 1;
    } else if (arg === '--bin=coven') {
      targetsCovenBin = true;
    }
  }

  return targetsCovenCli && targetsCovenBin;
}

/**
 * Return every stale `cargo test ... -p coven-cli ... --bin coven` command
 * appearing inside fenced shell blocks or inline code spans in a Markdown doc.
 */
export function findStaleCovenBinTestCommands(markdown) {
  const stale = [];
  for (const block of extractFencedShellBlocks(markdown)) {
    for (const line of extractLogicalShellLines(block)) {
      if (isStaleCovenBinTestCommand(line)) {
        stale.push(line);
      }
    }
  }

  const withoutFences = markdown.replace(/\r\n/g, '\n').replace(/`{3,}[\s\S]*?`{3,}/g, '');
  for (const match of withoutFences.matchAll(/`([^`\n]+)`/g)) {
    const candidate = match[1].trim();
    if (isStaleCovenBinTestCommand(candidate)) {
      stale.push(candidate);
    }
  }

  return stale;
}

/**
 * Extract a level-2 Markdown section by exact heading line.
 */
export function extractMarkdownSection(markdown, heading) {
  const lines = markdown.replace(/\r\n/g, '\n').split('\n');
  const start = lines.findIndex((line) => line.trim() === heading);
  if (start === -1) {
    return null;
  }

  let end = lines.length;
  for (let i = start + 1; i < lines.length; i += 1) {
    if (lines[i].startsWith('## ')) {
      end = i;
      break;
    }
  }

  return lines.slice(start, end).join('\n');
}

/**
 * Validate a qualification document against its selector contract.
 */
export function validateQualificationDoc(docPath, markdown, contract) {
  const errors = [];
  const shellCommands = extractFencedShellBlocks(markdown)
    .flatMap((block) => extractLogicalShellLines(block))
    .map(stripShellPipeline);

  for (const required of contract.requiredCommands) {
    if (!shellCommands.includes(required)) {
      errors.push(`${docPath} must run ${required}`);
    }
  }

  for (const stale of findStaleCovenBinTestCommands(markdown)) {
    errors.push(`${docPath} still selects binary test target: ${stale}`);
  }

  for (const preservedBuild of contract.preservedBuildCommands ?? []) {
    if (!markdown.includes(preservedBuild)) {
      errors.push(`${docPath} must preserve build command ${preservedBuild}`);
    }
  }

  return errors;
}

/**
 * Extract and validate the installed-Claude qualification bash snippet in
 * `docs/development/dev-verification.md`.
 */
export function validateInstalledClaudeSnippet(
  markdown,
  contract = INSTALLED_CLAUDE_QUALIFICATION_CONTRACT
) {
  const errors = [];
  const section = extractMarkdownSection(markdown, contract.heading);
  if (section === null) {
    return {
      snippet: null,
      errors: [`${contract.path} is missing section "${contract.heading}"`]
    };
  }

  const blocks = extractFencedShellBlocks(section);
  if (blocks.length === 0) {
    return {
      snippet: null,
      errors: [`${contract.path} section "${contract.heading}" has no shell block`]
    };
  }

  const snippet = blocks[0];
  const logicalLines = extractLogicalShellLines(snippet);

  if (!logicalLines.includes('set -euo pipefail')) {
    errors.push(`${contract.path} installed Claude snippet must enable "set -euo pipefail"`);
  }

  const pipedCommand = `${contract.requiredCommand} | tee "$scratch/result"`;
  if (!logicalLines.includes(pipedCommand)) {
    errors.push(`${contract.path} installed Claude snippet must run "${pipedCommand}"`);
  }

  if (!snippet.includes(contract.expectedPassSummary)) {
    errors.push(
      `${contract.path} installed Claude snippet must require "${contract.expectedPassSummary}"`
    );
  }

  for (const stale of findStaleCovenBinTestCommands(section)) {
    errors.push(`${contract.path} installed Claude section has stale binary selector: ${stale}`);
  }

  return { snippet, errors };
}

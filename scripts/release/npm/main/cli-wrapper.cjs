#!/usr/bin/env node
// Fallback launcher for the claude-rust npm wrapper, for installs where the
// postinstall did not run (--ignore-scripts): finds the native binary the same
// way install.cjs does and runs it, at the cost of a resident Node process.

'use strict'

const { spawnSync } = require('child_process')
const { constants } = require('os')
const { resolveBinary, wrapper } = require('./resolve.cjs')

function main() {
  let binary
  try {
    binary = resolveBinary()
  } catch (err) {
    console.error(`[${wrapper.name}] ${err.message}`)
    process.exit(1)
  }
  const result = spawnSync(binary.path, process.argv.slice(2), {
    stdio: 'inherit',
    env: { ...process.env, CLAUDE_CODE_INSTALLED_VIA_NPM_WRAPPER: '1' },
  })
  if (result.error) {
    console.error(`[${wrapper.name}] Failed to run ${binary.path}: ${result.error.message}`)
    process.exit(1)
  }
  if (result.signal) {
    process.exit(128 + (constants.signals[result.signal] ?? 0))
  }
  process.exit(result.status ?? 1)
}

main()

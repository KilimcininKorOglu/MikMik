#!/usr/bin/env node
// Postinstall for the claude-rust npm wrapper.
//
// Puts this machine's native binary (from the matching optional dependency)
// at bin/claude.exe, the path package.json's `bin` names, so `claude` runs the
// native program directly with no Node process in between. The `.exe` name
// with a stub that has no shebang makes npm's Windows shim exec the file
// directly; Unix ignores the extension.
//
// When no native binary is available the stub stays in place, explains the
// problem when run, and the install itself still succeeds; cli-wrapper.cjs is
// the manual fallback.

'use strict'

const {
  chmodSync,
  copyFileSync,
  linkSync,
  readFileSync,
  statSync,
  unlinkSync,
  writeFileSync,
} = require('fs')
const path = require('path')
const { resolveBinary, wrapper } = require('./resolve.cjs')

const tag = `[${wrapper.name} postinstall]`
const dest = path.join(__dirname, 'bin', 'claude.exe')
const fallback = `node ${path.join(__dirname, 'cli-wrapper.cjs')}`

// Hard link when possible (no second copy of a large binary), copy otherwise.
// The stub is restored if neither works, so `claude` keeps explaining itself.
function place(src) {
  const stub = statSync(dest).size < 4096 ? readFileSync(dest) : null
  unlinkSync(dest)
  try {
    try {
      linkSync(src, dest)
    } catch {
      copyFileSync(src, dest)
    }
  } catch (err) {
    if (stub) writeFileSync(dest, stub, { mode: 0o755 })
    throw err
  }
  if (process.platform !== 'win32') chmodSync(dest, 0o755)
}

function main() {
  let binary
  try {
    binary = resolveBinary()
  } catch (err) {
    console.error(`${tag} ${err.message}`)
    if (err.code === 'ENOTFOUND') {
      console.error('  Re-run the install without --omit=optional to fetch it.')
    }
    if (err.code !== 'EUNSUPPORTED') console.error(`  Fallback: ${fallback}`)
    return
  }
  try {
    place(binary.path)
  } catch (err) {
    console.error(`${tag} Failed to place ${binary.path}: ${err.message}`)
    console.error(`  Fallback: ${fallback}`)
    process.exitCode = 1
  }
}

main()

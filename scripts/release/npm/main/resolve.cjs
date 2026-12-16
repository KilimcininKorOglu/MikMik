// Shared by install.cjs and cli-wrapper.cjs: which native package serves this
// machine, and where its binary is.
//
// Platform keys are the ones the release manifests use: <os>-<arch>, with
// -musl on musl-based Linux. The wrapper package depends on one optional
// package per key, named `<wrapper name>-<key>`; npm installs only the one
// whose `os`/`cpu`/`libc` fields match.

'use strict'

const { spawnSync } = require('child_process')
const { readFileSync } = require('fs')
const { arch } = require('os')
const path = require('path')

const wrapper = require('./package.json')

const BINARIES = {
  'darwin-arm64': 'claude',
  'darwin-x64': 'claude',
  'linux-x64': 'claude',
  'linux-arm64': 'claude',
  'linux-x64-musl': 'claude',
  'linux-arm64-musl': 'claude',
  'win32-x64': 'claude.exe',
  'win32-arm64': 'claude.exe',
}

// glibc reports its runtime version in the process report; musl does not.
function isMusl() {
  if (process.platform !== 'linux') return false
  const report =
    typeof process.report?.getReport === 'function'
      ? process.report.getReport()
      : null
  return report != null && report.header?.glibcVersionRuntime === undefined
}

// An x64 Node running under Rosetta 2 still gets the native arm64 binary.
function underRosetta() {
  const result = spawnSync('sysctl', ['-n', 'sysctl.proc_translated'], {
    encoding: 'utf8',
  })
  return result.stdout?.trim() === '1'
}

function platformKey() {
  const os = process.platform
  let cpu = arch()
  if (os === 'linux') return `linux-${cpu}${isMusl() ? '-musl' : ''}`
  if (os === 'darwin' && cpu === 'x64' && underRosetta()) cpu = 'arm64'
  return `${os}-${cpu}`
}

class ResolveError extends Error {
  constructor(code, message) {
    super(message)
    this.code = code
  }
}

// The native binary for this machine, or a ResolveError saying why not.
function resolveBinary() {
  const key = platformKey()
  const binary = BINARIES[key]
  if (!binary) {
    throw new ResolveError(
      'EUNSUPPORTED',
      `Unsupported platform: ${process.platform} ${arch()}. Supported: ${Object.keys(BINARIES).join(', ')}`,
    )
  }
  const pkg = `${wrapper.name}-${key}`
  const version = (wrapper.optionalDependencies || {})[pkg]
  if (!version) {
    throw new ResolveError(
      'ENOTSHIPPED',
      `Native binaries for ${key} are not part of ${wrapper.name}@${wrapper.version}.`,
    )
  }
  let manifestPath
  try {
    manifestPath = require.resolve(`${pkg}/package.json`, {
      paths: [__dirname],
    })
  } catch {
    throw new ResolveError(
      'ENOTFOUND',
      `Native package "${pkg}" is not installed (installed with --omit=optional, or its download failed).`,
    )
  }
  let manifest
  try {
    manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
  } catch (err) {
    throw new ResolveError(
      'EUNREADABLE',
      `${manifestPath} cannot be read (${err instanceof SyntaxError ? 'not valid JSON' : err.code || err.message}).`,
    )
  }
  if (manifest.name !== pkg || manifest.version !== version) {
    throw new ResolveError(
      'EVERSION',
      `${manifestPath} is ${manifest.name}@${manifest.version}; ${wrapper.name}@${wrapper.version} needs ${pkg}@${version}.`,
    )
  }
  return { key, pkg, path: path.join(path.dirname(manifestPath), binary) }
}

module.exports = { platformKey, resolveBinary, ResolveError, wrapper }

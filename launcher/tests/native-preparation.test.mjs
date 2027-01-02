// VODKA Continued, 2026-12-30. The launcher asks Native whether its record of a preparation still holds.
import assert from 'node:assert/strict'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import ts from 'typescript'
import { launcherScript, modules } from './launcher-source.mjs'

const source = modules.find(module => module.fileName === 'preparation.ts').statements
  .filter(node => !ts.isImportDeclaration(node))
  .map(node => node.getText().replace(/^export /, '')).join('\n')
const script = launcherScript(source + '\n;({ beginPreparation, checkNativePreparation, finishPreparation, recheckNativePreparation, shadersReady })')

// A launcher that remembers a finished Native preparation from before.
async function fixture(answer) {
  const storage = new Map()
  const bindings = {
    config: {
      paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' },
      launch: { console: 'series-x', renderer: 'native' },
    },
    values: {}, boot: { appVersion: '1', nativePlay: true }, hardware: { gpu: 'fixture' },
    pathStates: { cacheDir: { state: 'ready' } }, shaderStats: { newlyTranslated: null },
    process: { kind: 'shaders', active: false, failed: false, cancelled: false },
    localStorage: { getItem: k => storage.get(k), setItem: (k, v) => storage.set(k, v) },
    asked: 0, drawn: 0,
    invoke: async command => { assert.equal(command, 'native_preparation_current'); bindings.asked++; return answer() },
    updateChrome() { bindings.drawn++ }, renderPane() {},
  }
  const before = runInNewContext(script, { ...bindings })
  before.beginPreparation()
  before.finishPreparation()
  assert.equal(before.shadersReady(), true)
  return { launcher: runInNewContext(script, bindings), bindings }
}

test('a replaced program or an updated game is not shown as ready', async () => {
  const { launcher, bindings } = await fixture(() => false)
  assert.equal(launcher.shadersReady(), true, 'the record alone says ready')
  await launcher.checkNativePreparation()
  assert.equal(launcher.shadersReady(), false)
  assert.ok(bindings.drawn > 0)
})

test('nothing reads as ready until Native has answered, and the record stands when it cannot say', async () => {
  for (const [answer, ready] of [[() => true, true], [() => null, true], [() => { throw new Error('older renderer') }, true]]) {
    let finish
    const { launcher } = await fixture(() => new Promise((resolve, reject) => { finish = () => { try { resolve(answer()) } catch (error) { reject(error) } } }))
    const check = launcher.checkNativePreparation()
    assert.equal(launcher.shadersReady(), false)
    finish()
    await check
    assert.equal(launcher.shadersReady(), ready)
  }
})

test('asked once for a game and cache folder, never for Legacy or during a run', async () => {
  const { launcher, bindings } = await fixture(() => true)
  bindings.process.active = true
  await launcher.checkNativePreparation()
  bindings.process.active = false
  bindings.config.launch.renderer = 'normal'
  await launcher.checkNativePreparation()
  assert.equal(bindings.asked, 0)
  bindings.config.launch.renderer = 'native'
  await launcher.checkNativePreparation()
  await launcher.checkNativePreparation()
  assert.equal(bindings.asked, 1)
  bindings.config.paths.gameDir = 'another game'
  await launcher.checkNativePreparation()
  assert.equal(bindings.asked, 2)
})

test('asked again after a run, and what was known stays until the answer', async () => {
  let fits = false, finish
  const { launcher, bindings } = await fixture(() => new Promise(resolve => { finish = () => resolve(fits) }))
  let check = launcher.checkNativePreparation(); finish(); await check
  assert.equal(launcher.shadersReady(), false)
  // A Play that prepares by itself ends; only the next answer may call it ready.
  bindings.process = { kind: 'play', active: true }
  await launcher.checkNativePreparation()
  bindings.process = { kind: 'play', active: false }
  fits = true
  check = launcher.checkNativePreparation()
  assert.equal(launcher.shadersReady(), false)
  finish(); await check
  assert.equal(launcher.shadersReady(), true)
  assert.equal(bindings.asked, 2)
})

test('a preparation that gets through outranks the answer from before it', async () => {
  const { launcher, bindings } = await fixture(() => false)
  await launcher.checkNativePreparation()
  launcher.beginPreparation()
  launcher.finishPreparation()
  assert.equal(launcher.shadersReady(), true)
})

test('Recheck all asks again, for a change made while the launcher is open', async () => {
  let fits = true, finish
  const { launcher, bindings } = await fixture(() => new Promise(resolve => { finish = () => resolve(fits) }))
  let check = launcher.checkNativePreparation(); finish(); await check
  assert.equal(launcher.shadersReady(), true)
  fits = false
  check = launcher.recheckNativePreparation()
  assert.equal(launcher.shadersReady(), true, 'what was known stays while asking again')
  finish(); await check
  assert.equal(launcher.shadersReady(), false)
  assert.equal(bindings.asked, 2)
})

test('where Native says current, a setting it does not prepare for cannot make the shaders stale', async () => {
  const { launcher, bindings } = await fixture(() => true)
  // The game writes this when it is left; the record was made without it.
  bindings.values.depth_of_field = 'on'
  assert.equal(launcher.shadersReady(), false, 'the record alone says not ready')
  await launcher.checkNativePreparation()
  assert.equal(launcher.shadersReady(), true)
  await launcher.recheckNativePreparation()
  assert.equal(launcher.shadersReady(), true)
})

test('a preparation under way is not ready on the strength of the answer about the one before it', async () => {
  const { launcher } = await fixture(() => true)
  await launcher.checkNativePreparation()
  launcher.beginPreparation()
  assert.equal(launcher.shadersReady(), false)
})

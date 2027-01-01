import assert from 'node:assert/strict'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import ts from 'typescript'
import { resolutionChoices, resolutionGroups } from '../src/controls.ts'
import { launcherScript, modules } from './launcher-source.mjs'

function load(file, bindings, result) {
  const source = modules.find(module => module.fileName === file).statements
    .filter(node => !ts.isImportDeclaration(node))
    .map(node => node.getText().replace(/^export /, '')).join('\n')
  return runInNewContext(launcherScript(source + '\n;' + result), bindings)
}

function fixture(overrides = {}) {
  const calls = []
  const idle = { active: false, cacheReady: false, downloading: false, virageInstalled: true, virageVersion: '1.1.2', runs: [] }
  const options = modules.find(module => module.fileName === 'render.ts').statements
    .find(node => ts.isFunctionDeclaration(node) && node.name?.text === 'resolutionOptions')
  const resolutionOptions = runInNewContext(launcherScript(options.getText() + '\n;resolutionOptions'), {
    definitions: new Map(), resolutionChoices, resolutionGroups, esc: String, formatChoiceLabel: String, ...overrides,
  })
  const api = load('pages/benchmark.ts', {
    resolutionOptions,
    esc: String, t: String, tx: (source, ...args) => args.reduce((text, arg, i) => text.replace(`{${i}}`, arg), source),
    formatChoiceLabel: String, getLanguage: () => 'en',
    isBusyProcess: () => false, pathsReady: () => true, requiredSetupFailure: () => undefined, shadersReady: () => true, nativeShadersReady: () => true, icons: {}, virageIcon: '',
    config: { paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' }, launch: { console: 'series-x' } },
    values: {}, confirmAction: async () => true,
    openBenchmarkRun: async id => calls.push(['open', id]),
    deleteBenchmarkRun: async id => calls.push(['delete', id]),
    checkVirageUpdate: async () => { calls.push(['check']); return { installedVersion: '1.0.0', latestVersion: '1.1.2', sizeBytes: 11643017, updateAvailable: true } },
    installVirage: async version => { calls.push(['install', version]); return version },
    removeVirage: async () => calls.push(['remove']),
    benchmarkHistory: async () => idle, updateChrome() {}, definitions: new Map(),
    flushPendingWrites: async () => calls.push('flush'), startBenchmark: async () => calls.push('start'),
    ...overrides,
  }, '({ page, renderBenchmark, renderDetail, manageRun, refresh, start, watchWaiting, checkUpdate, installOrUpdate, uninstall, selectable, unavailableReason, reportRuns })')
  api.page.history = { ...idle }
  return { ...api, calls }
}

test('Benchmark variants show all output groups and keep the selected size', () => {
  const { page, renderBenchmark } = fixture({ hardware: { displayWidth: 5120, displayHeight: 1440 } })
  page.variants.push({ resolution: '2160x1440', profile: 'current', upscaler: 'current', upscalerMode: 'current', textureDetail: 'current' })
  const select = renderBenchmark().match(/data-bench-field="resolution"[^>]*>([\s\S]*?)<\/select>/)[1]
  assert.equal(select.match(/<optgroup/g).length, 6)
  assert.equal(select.match(/<option /g).length, 25)
  assert.match(select, /value="current">Current<\/option><optgroup label="32:9">/)
  assert.match(select, /value="2160x1440" selected/)
})

test('VIrage is optional and can be installed, checked, updated, and removed', async () => {
  const { page, renderBenchmark, checkUpdate, installOrUpdate, uninstall, start, calls } = fixture()
  Object.assign(page.history, { virageInstalled: false, virageVersion: null })
  let html = renderBenchmark()
  assert.match(html, /data-bench-install/)
  assert.match(html, /data-bench-start disabled/)
  assert.match(html, /optional download from GitHub/)
  await start()
  assert.deepEqual(calls, [])

  await installOrUpdate(false)
  assert.deepEqual(calls, [['check'], ['install', '1.1.2']])

  Object.assign(page.history, { active: true, downloading: true })
  assert.match(renderBenchmark(), /Downloading VIrage…/)
  Object.assign(page.history, { active: false, downloading: false, virageInstalled: true, virageVersion: '1.0.0' })
  assert.match(renderBenchmark(), /Check for updates/)
  assert.match(renderBenchmark(), /data-bench-uninstall/)

  await checkUpdate()
  html = renderBenchmark()
  assert.match(html, /Update to 1\.1\.2/)
  assert.match(html, /VIrage 1\.1\.2 is available/)
  await installOrUpdate(true)
  assert.deepEqual(calls.at(-1), ['install', '1.1.2'])

  await uninstall()
  assert.deepEqual(calls.at(-1), ['remove'])

  Object.assign(page.history, { active: true, downloading: false })
  assert.match(renderBenchmark(), /Running…/)
  page.stopping = true
  assert.match(renderBenchmark(), /Stopping…/)
})

test('A failed VIrage check or update says why and keeps the installed version usable', async () => {
  const failures = { check: 'Could not download release metadata. Connection failed.', install: 'SHA-256 mismatch' }
  const { page, renderBenchmark, checkUpdate, installOrUpdate } = fixture({
    backendText: String,
    checkVirageUpdate: async () => { throw failures.check },
    installVirage: async () => { throw failures.install },
  })
  assert.equal(await checkUpdate(), undefined)
  let html = renderBenchmark()
  assert.match(html, /role="alert">Could not download release metadata/)
  assert.doesNotMatch(html, /data-bench-start disabled/)
  page.updateError = ''
  page.update = { installedVersion: '1.1.1', latestVersion: '1.1.2', sizeBytes: 1, updateAvailable: true }
  await installOrUpdate(true)
  assert.equal(page.installing, false)
  html = renderBenchmark()
  assert.match(html, /SHA-256 mismatch/)
  assert.match(html, /data-bench-update/)
  assert.doesNotMatch(html, /data-bench-start disabled/)

  // Offline without VIrage: the reason shows beside the Install button.
  Object.assign(page, { error: '', update: undefined })
  Object.assign(page.history, { virageInstalled: false, virageVersion: null })
  await installOrUpdate(false)
  html = renderBenchmark()
  assert.match(html, /role="alert">Could not download release metadata/)
  assert.equal(html.match(/data-bench-install/g).length, 1)
})

test('Native needs its own preparation and labels runs independently of the current selection', async () => {
  const config = {
    paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' },
    launch: { console: 'series-x', renderer: 'native' },
  }
  const process = { kind: 'shaders', active: false, failed: false, cancelled: false }
  const storage = new Map()
  const bindings = {
    config, values: {}, process, shaderStats: { newlyTranslated: null },
    hardware: { gpu: 'fixture' }, boot: { appVersion: '1' }, pathStates: { cacheDir: { state: 'ready' } },
    localStorage: { getItem: k => storage.get(k), setItem: (k, v) => storage.set(k, v) },
  }
  const prepare = () => load('preparation.ts', { ...bindings }, '({ beginPreparation, finishPreparation, shadersReady, nativeShadersReady })')
  const preparation = prepare()
  let compiled = null
  const { page, refresh, renderBenchmark, renderDetail } = fixture({
    config, shadersReady: preparation.shadersReady, nativeShadersReady: preparation.nativeShadersReady,
    benchmarkHistory: async () => ({ active: false, cacheReady: true, nativeReady: compiled, virageInstalled: true, virageVersion: '1.1.2', runs: [] }),
  })
  await refresh()
  assert.match(renderBenchmark(), /Benchmark · Native/)
  assert.match(renderBenchmark(), /data-bench-start disabled/)
  for (const reason of ['failed', 'cancelled']) {
    preparation.beginPreparation()
    process[reason] = true
    preparation.finishPreparation()
    process[reason] = false
    assert.match(renderBenchmark(), /data-bench-start disabled/)
  }
  preparation.beginPreparation()
  preparation.finishPreparation()
  assert.equal(prepare().shadersReady(), true)
  assert.match(renderBenchmark(), /data-bench-start disabled/, 'Prepare Shaders alone compiles nothing for the driver')
  compiled = 1000
  await refresh()
  assert.doesNotMatch(renderBenchmark(), /data-bench-start disabled/)
  const run = { id: 'run-2', started: 2, variant: 0, repeat: 1, track: 'atlantic', passes: [], settings: { renderer: 'native' } }
  page.history.runs = [run]
  config.launch.renderer = 'normal'
  assert.match(renderBenchmark(), /Native · Current settings/)
  assert.match(renderDetail(run), /Native · /)
  assert.match(renderDetail({ ...run, settings: {} }), /Legacy · /)
})

test('Native asks for a start of the game until its shaders are compiled', async () => {
  const storage = new Map()
  const hardware = { gpu: 'RTX 4090', driverVersion: '621.47' }
  const config = {
    paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' },
    launch: { console: 'series-x', renderer: 'native' },
  }
  const { nativeShadersReady } = load('preparation.ts', {
    state: undefined, config, hardware, localStorage: { getItem: k => storage.get(k), setItem: (k, v) => storage.set(k, v) },
  }, '({ nativeShadersReady })')
  let compiled = null
  let asked = 0
  const { page, refresh, start, watchWaiting, renderBenchmark, calls } = fixture({
    config, hardware, nativeShadersReady,
    benchmarkHistory: async () => { asked++; return { active: false, cacheReady: false, nativeReady: compiled, virageInstalled: true, virageVersion: '1.1.2', runs: [] } },
  })
  const disabled = () => /data-bench-start disabled/.test(renderBenchmark())
  await refresh()
  assert.equal(disabled(), true)
  assert.match(renderBenchmark(), /⚠️<\/span> Run the game first: your graphics driver has not compiled the shader pipelines yet/)
  assert.match(renderBenchmark(), /data-process="play"/)
  assert.doesNotMatch(renderBenchmark(), /data-process="shaders"/)
  await start()
  assert.deepEqual(calls, [], 'a blocked benchmark does not start')

  // The game has been started and closed while the page stayed open.
  compiled = 1000
  await watchWaiting()
  assert.equal(disabled(), false)
  assert.doesNotMatch(renderBenchmark(), /data-process="play"/)
  const before = asked
  await watchWaiting()
  assert.equal(asked, before, 'nothing is asked for once it is ready')

  // Another driver has not compiled anything until a start of the game says so again.
  hardware.driverVersion = '617.42'
  assert.equal(disabled(), true)
  compiled = 2000
  await watchWaiting()
  assert.equal(disabled(), false)

  // Legacy keeps its own condition.
  compiled = null
  await refresh()
  config.launch.renderer = 'normal'
  assert.equal(disabled(), false)
  assert.doesNotMatch(renderBenchmark(), /data-process="play"/)
})

test('A populated cache does not stand in for prepared shaders, and profile changes only add a hint', async () => {
  const { renderBenchmark: blocked, refresh: reread } = fixture({
    shadersReady: () => false,
    benchmarkHistory: async cacheDir => ({ active: false, cacheReady: cacheDir === 'cache', virageInstalled: true, virageVersion: '1.1.2', runs: [] }),
  })
  await reread()
  // Health would still say "Not checked" here, so Start stays off and offers the same preparation.
  assert.match(blocked(), /data-bench-start disabled/)
  assert.match(blocked(), /data-process="shaders"/)

  // The current settings are prepared; no other profile is.
  const { page, renderBenchmark, refresh } = fixture({ shadersReady: profile => profile === undefined })
  await refresh()
  assert.doesNotMatch(renderBenchmark(), /data-bench-start disabled/)
  assert.match(renderBenchmark(), /Frame generation is always off/)
  const variant = { profile: 'series-x', resolution: 'current', upscaler: 'current', upscalerMode: 'current', textureDetail: 'current' }
  page.variants.push(variant)
  assert.doesNotMatch(renderBenchmark(), /different console profile/)
  variant.profile = 'series-s'
  assert.match(renderBenchmark(), /different console profile/)
  assert.doesNotMatch(renderBenchmark(), /data-bench-start disabled/)
  const baselineOnly = fixture({ shadersReady: profile => profile !== 'series-s' })
  baselineOnly.page.variants.push(variant)
  assert.match(baselineOnly.renderBenchmark(), /different console profile/)
  const fresh = fixture()
  fresh.page.variants.push(variant)
  assert.doesNotMatch(fresh.renderBenchmark(), /different console profile/)
})

test('Start waits for pending settings and aborts on write failure or Stop', async () => {
  const ready = fixture()
  await ready.start()
  assert.deepEqual(ready.calls, ['flush', 'start'])
  const failed = fixture({ flushPendingWrites: async () => { throw Error('write failed') } })
  await failed.start()
  assert.match(failed.page.error, /write failed/)
  assert.equal(failed.page.pending, false)
  assert.deepEqual(failed.calls, [])
  const stopped = fixture({ flushPendingWrites: async () => { stopped.page.stopping = true } })
  await stopped.start()
  assert.deepEqual(stopped.calls, [])
})

test('Details show pacing, open the selected folder and drop deleted runs from comparisons', async () => {
  const { page, renderDetail, manageRun, calls } = fixture()
  const run = { id: 'run-1', started: 1, passes: [], track: 'atlantic', variant: 0, settings: { vsync: 'on', frame_pacing: 'off' } }
  page.history.runs = [run]
  page.detail = run.id
  page.selected = [run.id, 'run-2']
  assert.match(renderDetail(run), /VSync<\/dt><dd>on/)
  assert.match(renderDetail(run), /Smooth frame pacing<\/dt><dd>off/)
  page.history.active = true
  assert.match(renderDetail(run), /data-bench-delete="run-1" disabled/)
  await manageRun(run.id, false)
  await manageRun(run.id, true)
  assert.deepEqual(calls, [['open', 'run-1']])
  page.history.active = false
  await manageRun(run.id, true)
  assert.deepEqual(calls.at(-1), ['delete', 'run-1'])
  assert.equal(page.detail, '')
  assert.deepEqual([...page.selected], ['run-2'])
  assert.equal(page.history.runs.length, 0)
})

test('PNG report uses its translated heading and finite chart coordinates for invalid frame times', async () => {
  const labels = []
  const ctx = new Proxy({
    fillText: label => labels.push(label),
    roundRect: (...args) => assert.ok(args.slice(0, 4).every(Number.isFinite)),
    measureText: () => ({ width: 10 }),
  }, { get: (target, key) => target[key] ?? (() => {}) })
  const canvas = { getContext: () => ctx, toBlob: done => done({}) }
  const { renderReport, fpsAt } = load('pages/benchmark/report.ts', {
    Image: class { async decode() {} }, virageIcon: '',
    Path2D: class { addPath() {} }, document: { createElement: () => canvas },
    getComputedStyle: () => ({ getPropertyValue: () => '' }),
  }, '({ renderReport, fpsAt })')
  for (const ms of [0, -1, Infinity, NaN, Number.MIN_VALUE]) assert.equal(fpsAt(ms), 0)
  assert.equal(fpsAt(20), 50)
  await renderReport([{ summary: { fps_mean: 60, frametime_p95_ms: 0, frametime_p99_ms: -1 } }], {
    title: 'Rapport', credit: 'Avec VIrage', track: 'Atlantic', name: () => 'A', renderer: () => 'Native', number: String, vram: () => 'VRAM  5.8 GB', settings: () => [],
    metrics: ['FPS', 'p95', 'p99'],
  })
  assert.ok(labels.includes('Rapport · Atlantic'))
  assert.ok(labels.some(label => label.includes('Native')))
  assert.ok(labels.includes('VRAM  5.8 GB'))
  assert.ok(labels.some(label => label.startsWith('Avec VIrage')))
})

test('Runs show their peak video memory, and older ones without a record a dash', () => {
  const { page, renderBenchmark, renderDetail } = fixture()
  const run = (id, vram) => ({
    id, vram, batch: 'b', variant: 0, repeat: 1, warmup: false, started: 1, track: 'atlantic', trackHash: 't', status: 'complete',
    passes: [], settings: {}, summary: { fps_mean: 60, frametime_p95_ms: 20, frametime_p99_ms: 25 },
  })
  page.history.runs = [run('a', { peakMb: 5939, medianMb: 5363, budgetMb: 7168 }), run('b', null)]
  assert.match(renderBenchmark(), /Peak VRAM<\/th>/)
  assert.match(renderBenchmark(), /<td>5\.8 GB<\/td>/)
  assert.match(renderDetail(page.history.runs[0]), /Peak VRAM<\/dt><dd>5\.8 GB \/ 7\.0 GB/)
  assert.doesNotMatch(renderDetail(page.history.runs[1]), /Peak VRAM/)
  page.history.runs = [run('b', null)]
  assert.doesNotMatch(renderBenchmark(), / GB<\/td>/)
})

test('Runs are compared only if the same generation of VIrage measured them', () => {
  const { page, selectable, unavailableReason, reportRuns } = fixture()
  const run = (id, virage) => ({
    id, virage, batch: 'b', variant: 0, repeat: 1, warmup: false, started: 1, track: 'atlantic', trackHash: 't', status: 'complete',
    passes: [], settings: {}, summary: { fps_mean: 60, frametime_p95_ms: 20, frametime_p99_ms: 25 },
  })
  const [old, one, next] = page.history.runs = [run('a', '0.7.3'), run('b', '1.0.0'), run('c', '1.0.1')]
  page.selected = ['b']
  assert.equal(selectable(next), true)
  assert.equal(selectable(old), false)
  assert.match(unavailableReason(old), /another version of VIrage/)
  page.selected = ['b', 'c']
  assert.equal(reportRuns().length, 2)
  page.selected = ['a', one.id]
  assert.equal(reportRuns(), undefined)
})

test('Missing load counters explain how to rebuild them, other failures do not', () => {
  const { page, renderBenchmark, renderDetail } = fixture({ backendText: String })
  const run = message => ({ id: 'a', passes: [], settings: {}, duration: 60, message })
  for (const reason of ['stopped responding', 'unavailable; see load.stderr.log']) {
    const html = renderDetail(run(`Windows load counters ${reason} (VIrage failed (exit code: 19))`))
    assert.match(html, /rebuild the Windows performance counters/)
    assert.match(html, /C:\\Windows\\System32\\lodctr\.exe \/R\nC:\\Windows\\SysWOW64\\lodctr\.exe \/R\nwinmgmt \/resyncperf/)
  }
  assert.doesNotMatch(renderDetail(run('VIrage failed (exit code: 13)')), /lodctr/)
  page.error = 'Error: Windows load counters stopped responding'
  assert.match(renderBenchmark(), /role="alert"[\s\S]*lodctr/)
})

test('A PC too busy for the benchmark names the programs', () => {
  const { page, renderBenchmark, renderDetail } = fixture({
    backendText: String,
    tx: (source, ...args) => args.reduce((text, arg, i) => text.replace(`{${i}}`, arg), source).replaceAll('<', '&lt;').replaceAll('>', '&gt;'),
  })
  const message = 'Background CPU/GPU load stayed above limits; see load.jsonl (VIrage failed (exit code: 16))'
  const run = { id: 'a', passes: [], settings: {}, duration: 60, message, busy: [{ name: '<chrome>', percent: 12 }, { name: 'obs64', percent: 6 }] }
  assert.match(renderDetail(run), /below 15% of the processor[\s\S]*&lt;chrome&gt; \(12%\), obs64 \(6%\)/)
  assert.doesNotMatch(renderDetail({ ...run, busy: [] }), /Busiest programs/)
  assert.doesNotMatch(renderDetail({ ...run, message: 'VIrage failed (exit code: 13)' }), /Busiest|below 15%/)
  page.error = message
  assert.match(renderBenchmark(), /role="alert"[\s\S]*below 15% of the processor/)
})

test('A closed game window is told apart from a crash during the flight', () => {
  const { renderDetail } = fixture({ backendText: String })
  const detail = code => renderDetail({ id: 'a', passes: [], settings: {}, duration: 60, message: `Victory exited during flyover (${code}) (VIrage failed (exit code: 13))` })
  assert.match(detail(0), /The game window was closed/)
  assert.doesNotMatch(detail(3221225477), /The game window was closed/)
})

test('Start stays off while any condition is not met, and says each one under the button', () => {
  const ready = () => ({ active: false, cacheReady: false, downloading: false, virageInstalled: true, virageVersion: '1.0.0', runs: [] })
  const draw = overrides => {
    const made = fixture(overrides)
    made.page.history = ready()
    return made.renderBenchmark()
  }
  assert.doesNotMatch(draw({}), /data-bench-start disabled|bench-blocked/)
  for (const [overrides, said] of [
    [{ pathsReady: () => false }, /Choose the game, VODKA and data folders/],
    [{ requiredSetupFailure: () => ({ status: 'bad' }) }, /Finish the required setup first/],
    [{ updateInstalling: true }, /Wait for the installation to finish/],
    [{ runtimeBusy: true }, /Wait for the installation to finish/],
    [{ setupBusy: 'setup' }, /Wait for the installation to finish/],
    [{ runtimeAuto: { active: true } }, /Wait for the installation to finish/],
    [{ process: { active: true, kind: 'shaders' } }, /Wait for shader preparation to finish/],
    [{ isBusyProcess: () => true }, /Close the game before starting VIrage/],
    [{ shadersReady: () => false }, /Prepare shaders before benchmarking/],
  ]) {
    const drawn = draw(overrides)
    assert.match(drawn, /data-bench-start disabled/, String(said))
    assert.match(drawn, /data-bench-start[^]*<\/button><\/div><div class="bench-blocked"[^>]*><p><span aria-hidden="true">⚠️<\/span>/)
    assert.match(drawn, said)
  }
  // Two at once are both said.
  const both = draw({ updateInstalling: true, shadersReady: () => false })
  assert.equal(both.match(/⚠️/g).length, 2)
})

test('Native with compiled pipelines still waits while Health says the shaders are not checked', async () => {
  const config = { paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' }, launch: { console: 'series-x', renderer: 'native' } }
  const made = fixture({ config, shadersReady: () => false, benchmarkHistory: async () => ({ active: false, cacheReady: true, nativeReady: 1000, virageInstalled: true, virageVersion: '1.1.2', runs: [] }) })
  await made.refresh()
  assert.match(made.renderBenchmark(), /data-bench-start disabled/)
  assert.match(made.renderBenchmark(), /Prepare shaders before benchmarking/)
  assert.doesNotMatch(made.renderBenchmark(), /Run the game first/)
})

test('After a Fast preparation Legacy may start, and is told that the pipelines are built during the run', () => {
  const draw = (renderer, prepareMode, overrides = {}) => {
    const config = { paths: { gameDir: 'game', larpExe: 'core', dataDir: 'data', cacheDir: 'cache' }, launch: { console: 'series-x', renderer, prepareMode } }
    const made = fixture({ config, ...overrides })
    made.page.history = { active: false, cacheReady: false, nativeReady: 1000, downloading: false, virageInstalled: true, virageVersion: '1.0.0', runs: [] }
    made.page.historyCacheDir = 'cache'
    return made.renderBenchmark()
  }
  const fast = draw('normal', 'fast')
  assert.doesNotMatch(fast, /data-bench-start disabled/)
  assert.match(fast, /data-bench-start[^]*<div class="bench-blocked"[^>]*><p><span aria-hidden="true">⚠️<\/span> Fast shader preparation: the pipelines are built during the run/)
  assert.doesNotMatch(draw('normal', 'full'), /bench-blocked/)
  assert.doesNotMatch(draw('normal', 'balanced'), /bench-blocked/)
  // Native's pipelines are waited for, so there is nothing to warn of.
  assert.doesNotMatch(draw('native', 'fast'), /bench-blocked/)
  // Before the preparation it is what Start waits for that is said.
  const unprepared = draw('normal', 'fast', { shadersReady: () => false })
  assert.match(unprepared, /data-bench-start disabled/)
  assert.doesNotMatch(unprepared, /Fast shader preparation/)
})

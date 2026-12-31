// VODKA Continued, 2026-12-30. Keep a shader record for each renderer, after ciborg900's #549 (51aba3bc). It follows cloudbywu's #553, in a smaller form.
// VODKA Continued, 2026-12-30. Do not show a Native preparation as ready that Native would make anew.
import { invoke } from '@tauri-apps/api/core'
import { state } from './state'
import { views } from './views'

// The backend validates folders, but does not inspect a cache at startup.
// Only a completed, non-legacy run for these inputs can establish readiness.
function preparationPaths(): string {
  const { gameDir, larpExe, dataDir, cacheDir, shaderReplace } = state.config.paths
  return JSON.stringify([gameDir, larpExe, dataDir, cacheDir, shaderReplace])
}

function preparationInputs(profile = state.config.launch.console, renderer = state.config.launch.renderer): string {
  const effects = ['depth_of_field', 'vignette', 'aim_vignette', 'dark_edges', 'heat_haze']
  const { launch } = state.config
  // Balanced and Full prepare pipelines for one console (`--console`). Fast has none.
  return JSON.stringify([preparationPaths(), launch.prepareMode, launch.prepareMode === 'fast' ? null : profile,
    ...effects.map(key => state.values[key]), ...(renderer === 'native' ? ['native'] : [])])
}

// Each renderer has its own record: preparing or playing one says nothing of the other.
function preparationKey(profile = state.config.launch.console, renderer = state.config.launch.renderer): string {
  return renderer === 'native' ? `native ${profile}` : profile
}

let activeInputs: { paths: string; settings: string; key: string; native: boolean; playing: boolean } | undefined
// Benchmark variants can use a different profile from the one currently selected.
const preparedProfiles = new Map<string, string>()
let preparedInputs: string | undefined
let launchAfter = false

// What was prepared outlives the launcher: without this every start said
// "Not checked" (#118). A new version, card or driver makes shaders anew.
const PREPARED_KEY = 'vodka.prepared-shaders'

function preparedFor(inputs: string): string {
  return JSON.stringify([state.boot.appVersion, state.hardware?.gpu, state.hardware?.driverVersion, inputs])
}

function keptPreparations(): Record<string, string> {
  try {
    const kept: unknown = JSON.parse(localStorage.getItem(PREPARED_KEY) ?? '{}')
    return kept && typeof kept === 'object' && !Array.isArray(kept) ? ownRecords(kept as Record<string, string>) : {}
  } catch { return {} }
}

// Before each renderer had its own record, Native's stood under the profile alone. What it was made for names Native.
function ownRecords(kept: Record<string, string>): Record<string, string> {
  for (const [key, record] of Object.entries(kept)) {
    if (key.startsWith('native ')) continue
    try {
      if (!(JSON.parse(JSON.parse(record)[3]) as unknown[]).includes('native')) continue
    } catch { continue }
    kept[`native ${key}`] ??= record
    delete kept[key]
  }
  return kept
}

function keepPreparation(key: string, inputs?: string): void {
  const kept = keptPreparations()
  if (inputs) kept[key] = preparedFor(inputs)
  else delete kept[key]
  try { localStorage.setItem(PREPARED_KEY, JSON.stringify(kept)) } catch { /* This session still knows. */ }
}

function keptReady(key: string, inputs: string): boolean {
  if (!state.hardware || ['missing', 'error'].includes(state.pathStates.cacheDir.state)) return false
  return keptPreparations()[key] === preparedFor(inputs)
}

function shadersReady(profile?: string, renderer = state.config.launch.renderer): boolean {
  if (renderer === 'native' && nativeAnswer) return nativeAnswer === 'current'
  const inputs = preparationInputs(profile, renderer), key = preparationKey(profile, renderer)
  if (profile !== undefined) return preparedProfiles.get(key) === inputs || keptReady(key, inputs)
  return preparedInputs === inputs || keptReady(key, inputs)
}

// The records are the launcher's own notes. For Native they can be wrong both ways: they miss a replaced program or
// an updated game, and go stale over what Native does not prepare for, such as depth of field changed in the game.
// So Native is asked, and where it has answered, its answer decides.
let askedAbout = ''
let knownAbout = ''
let nativeQuestion = 0
let nativeAnswer: 'asking' | 'current' | 'outdated' | undefined

// Asked at the first draw, after every run, and for another game or cache folder. Until the first answer about
// those folders, nothing reads as ready.
async function checkNativePreparation(): Promise<void> {
  // A run can change the answer: ask again when it is over.
  if (state.process?.active) { askedAbout = ''; return }
  if (!state.boot?.nativePlay || state.config.launch.renderer !== 'native') return
  const about = JSON.stringify([state.config.paths.gameDir, state.config.paths.cacheDir])
  if (about === askedAbout) return
  askedAbout = about
  const mine = ++nativeQuestion
  if (about !== knownAbout) nativeAnswer = 'asking'
  redrawReadiness()
  let fits: boolean | null = null
  try { fits = await invoke<boolean | null>('native_preparation_current', { config: state.config }) }
  catch { /* It cannot say, and the record stands. */ }
  if (mine !== nativeQuestion) return
  knownAbout = about
  nativeAnswer = fits == null ? undefined : fits ? 'current' : 'outdated'
  redrawReadiness()
}

// "Recheck all" on Health: asked again whatever was answered, and what was known stays until the new answer.
function recheckNativePreparation(): Promise<void> {
  askedAbout = ''
  return checkNativePreparation()
}

function redrawReadiness(): void {
  views.updateChrome()
  views.renderPane('Benchmark')
}

function forgetNativeAnswer(): void {
  nativeQuestion++
  nativeAnswer = undefined
}

// A preparation or a start that just got through is newer than any answer.
function nativeIsCurrent(): void {
  nativeQuestion++
  nativeAnswer = 'current'
}

const NATIVE_KEY = 'vodka.native-shaders'

/** Whether a start of the game has compiled Native's shaders for this card and driver; `compiled` is when it did. */
function nativeShadersReady(compiled: number | null | undefined): boolean {
  if (compiled == null) return false
  if (!state.hardware) return true
  const card = JSON.stringify([state.hardware.gpu, state.hardware.driverVersion])
  let seen: { card?: string; compiled?: number } | null = null
  try { seen = JSON.parse(localStorage.getItem(NATIVE_KEY) ?? 'null') } catch { /* Seen for the first time. */ }
  // The record outlives a driver update, after which the game compiles everything again.
  if (seen?.compiled === compiled && seen.card !== card) return false
  try { localStorage.setItem(NATIVE_KEY, JSON.stringify({ card, compiled })) } catch { /* This session still knows. */ }
  return true
}

function playWhenDone(): boolean {
  return launchAfter
}

function setPlayWhenDone(value: boolean): void {
  launchAfter = value
}

// Native Play prepares what is missing by itself, so its start is followed too.
function beginPreparation(): void {
  const playing = state.process?.kind === 'play'
  const renderer = state.config.launch.renderer
  const native = renderer === 'native'
  activeInputs = playing && !native ? undefined : { paths: preparationPaths(),
    settings: preparationInputs(undefined, renderer), key: preparationKey(undefined, renderer), native, playing }
  // Starting to play undoes nothing that was already prepared.
  if (playing || !activeInputs) return
  if (activeInputs.native) forgetNativeAnswer()
  preparedProfiles.delete(activeInputs.key)
  keepPreparation(activeInputs.key)
  preparedInputs = undefined
}

// Only this line proves that native Play got through: closing the window while it prepares ends the run well too.
function noteNativeStart(text: string): boolean {
  const inputs = activeInputs
  if (!inputs?.playing || !text.includes('everything is in place; the game begins')) return false
  activeInputs = undefined
  if (inputs.paths !== preparationPaths()) return false
  preparedInputs = inputs.settings
  preparedProfiles.set(inputs.key, inputs.settings)
  keepPreparation(inputs.key, inputs.settings)
  nativeIsCurrent()
  return true
}

// Consume the one-shot request even on cancellation, failure or a path change.
function finishPreparation(): boolean {
  const inputs = activeInputs
  activeInputs = undefined
  const requested = launchAfter
  launchAfter = false
  const status = state.process
  if (!inputs || !status || status.active || status.kind !== 'shaders' || status.cancelled ||
      status.failed || state.stopping || state.shaderStats.compatibility ||
      status.message === 'Shader translation finished in compatibility mode') return false
  const { done, total } = state.shaderStats
  // A successful Native prepare publishes a checked generation without
  // printing Normal's translation totals.
  if (!inputs.native && total != null && (!total || done == null || done < total)) return false
  if (inputs.paths !== preparationPaths()) return false
  if (inputs.native || state.shaderStats.newlyTranslated != null) {
    preparedInputs = inputs.settings
    preparedProfiles.set(inputs.key, inputs.settings)
    keepPreparation(inputs.key, inputs.settings)
    if (inputs.native) nativeIsCurrent()
  }
  return requested && state.ready && !state.cacheWrite && (!state.cacheEdit || state.cacheEdit.value === state.config.paths.cacheDir)
}

export { beginPreparation, checkNativePreparation, finishPreparation, nativeShadersReady, noteNativeStart, playWhenDone, recheckNativePreparation, setPlayWhenDone, shadersReady }

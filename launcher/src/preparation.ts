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

function preparationInputs(profile = state.config.launch.console): string {
  const effects = ['depth_of_field', 'vignette', 'aim_vignette', 'dark_edges', 'heat_haze']
  const { launch } = state.config
  // Balanced and Full prepare pipelines for one console (`--console`). Fast has none.
  return JSON.stringify([preparationPaths(), launch.prepareMode, launch.prepareMode === 'fast' ? null : profile,
    ...effects.map(key => state.values[key]), ...(launch.renderer === 'native' ? ['native'] : [])])
}

let activeInputs: { paths: string; settings: string; profile: string; native: boolean } | undefined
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
    return kept && typeof kept === 'object' && !Array.isArray(kept) ? kept as Record<string, string> : {}
  } catch { return {} }
}

function keepPreparation(profile: string, inputs?: string): void {
  const kept = keptPreparations()
  if (inputs) kept[profile] = preparedFor(inputs)
  else delete kept[profile]
  try { localStorage.setItem(PREPARED_KEY, JSON.stringify(kept)) } catch { /* This session still knows. */ }
}

function keptReady(profile: string): boolean {
  if (!state.hardware || ['missing', 'error'].includes(state.pathStates.cacheDir.state)) return false
  return keptPreparations()[profile] === preparedFor(preparationInputs(profile))
}

function shadersReady(profile?: string): boolean {
  if (state.config.launch.renderer === 'native' && nativeAnswer) return nativeAnswer === 'current'
  if (profile !== undefined) return preparedProfiles.get(profile) === preparationInputs(profile) || keptReady(profile)
  return (!!preparedInputs && preparedInputs === preparationInputs()) || keptReady(state.config.launch.console)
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

function playWhenDone(): boolean {
  return launchAfter
}

function setPlayWhenDone(value: boolean): void {
  launchAfter = value
}

function beginPreparation(): void {
  activeInputs = {
    paths: preparationPaths(), settings: preparationInputs(), profile: state.config.launch.console,
    native: state.config.launch.renderer === 'native',
  }
  if (activeInputs.native) forgetNativeAnswer()
  preparedProfiles.delete(activeInputs.profile)
  keepPreparation(activeInputs.profile)
  preparedInputs = undefined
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
    preparedProfiles.set(inputs.profile, inputs.settings)
    keepPreparation(inputs.profile, inputs.settings)
    if (inputs.native) nativeIsCurrent()
  }
  return requested && state.ready && !state.cacheWrite && (!state.cacheEdit || state.cacheEdit.value === state.config.paths.cacheDir)
}

export { beginPreparation, checkNativePreparation, finishPreparation, playWhenDone, recheckNativePreparation, setPlayWhenDone, shadersReady }

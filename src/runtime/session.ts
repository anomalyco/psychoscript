import { compileCell } from "../compiler/compile.js"
import type { CellBindingKind } from "../compiler/scope.js"
import { fromJson, type Json } from "../data.js"
import { Cell, HOLE } from "../opcodes.js"
import type { SavedCellBinding, SavedCellSource } from "../snapshot.js"
import { fromBytes, hash, header, type Snapshot, SnapshotError, toBytes } from "../snapshot/snapshot.js"
import { Interrupted } from "./contract.js"
import { normalizeError } from "./errors.js"
import {
  checkMaxBytes,
  finishExecution,
  instantiate,
  parseProgram,
  type Result,
  Running,
  type RunOptions,
  type Setup,
  SuspendError,
} from "./execute.js"
import type { Interpreter } from "./interpreter.js"
import type { Binding, Diagnostic } from "./model.js"
import { Arr, ArrayBufferObj, Bytes, DataViewObj, MapObj, Obj, SetObj, type Value } from "./objects.js"
import type { ProgramOptions, SuspendOptions } from "./options.js"
import { typeofValue } from "./references.js"
import { Interruption } from "./signals.js"

export type SessionBindingKind = CellBindingKind

/** A shallow summary of one initialized top-level binding in a session. */
export type SessionBinding = {
  readonly name: string
  readonly kind: SessionBindingKind
  readonly type: string
  /** String length, item/entry/property count, or byte length, depending on the value. */
  readonly sizeHint: number
  readonly preview: string
  /** The cell id that first created this binding. */
  readonly cellId: string
}

/**
 * A persistent interpreter session: top-level declarations live in `Cell`s across sequential `eval` calls,
 * host globals stay attached across calls, and idle state serializes with the VM's snapshot format.
 */
export class CellSession<R = never> {
  private readonly bindingsMap = new Map<string, SavedCellBinding>()
  private readonly orphans = new Map<string, Map<CellBindingKind, Cell>>()
  private readonly sources = new Map<string, SavedCellSource>()
  private readonly ctx: Interpreter<R>
  private readonly setup: Setup<R>
  private readonly run: { id: string; metadata: Json }
  private readonly hostNames: ReadonlySet<string>
  private nextSource = 0
  private busy = false

  private constructor(
    setup: Setup<R>,
    run: { id: string; metadata: Json },
    ctx: Interpreter<R>,
    hostNames: ReadonlySet<string>,
  ) {
    this.setup = setup
    this.run = run
    this.ctx = ctx
    this.hostNames = hostNames
    ctx.vm.sessionCells = this.bindingsMap
    ctx.vm.hosts.runId = run.id
  }

  static create<R>(setup: Setup<R>, options?: ProgramOptions): CellSession<R> {
    const run = { id: options?.runId ?? crypto.randomUUID(), metadata: null as Json }
    const hostNames = new Set<string>()
    const ctx = instantiate(setup, run, options?.bindings, true, hostNames)
    return new CellSession(setup, run, ctx, hostNames)
  }

  static restore<R>(setup: Setup<R>, saved: Snapshot | Uint8Array | unknown): CellSession<R> {
    try {
      const state = saved instanceof Uint8Array ? fromBytes(saved) : saved
      const saw = header(state)
      if (saw.session === undefined) {
        throw new SnapshotError("This state is a suspended run; resume it with runtime.resume().")
      }
      const resumed: Setup<R> = {
        ...setup,
        limits: {
          timeoutMs: saw.limits.timeoutMs ?? undefined,
          maxOutputBytes: saw.limits.maxOutputBytes ?? undefined,
          maxValueDepth: saw.limits.maxValueDepth,
        },
      }
      const run = { id: saw.runId, metadata: saw.metadata }
      const hostNames = new Set<string>()
      const ctx = instantiate(resumed, run, undefined, true, hostNames)
      const session = new CellSession(resumed, run, ctx, hostNames)
      const snapshot = ctx.vm.restore(state, {
        parse: (code, id) => {
          const parsed = parseProgram(code, id)
          if (!parsed.ok) throw new SnapshotError(`A saved source no longer parses: ${parsed.error.message}`)
          return parsed.source
        },
        interruption: () => new Interruption(),
        session: { bindings: session.bindingsMap, orphans: session.orphans },
      })
      for (const source of snapshot.header.sources) {
        session.sources.set(source.id, {
          id: source.id,
          code: source.code,
          textHash: source.hash,
          outer: source.outer!,
        })
      }
      session.nextSource = snapshot.header.session!.nextSource
      return session
    } catch (error) {
      throw error instanceof SnapshotError ? error : new SnapshotError(String(error))
    }
  }

  /** Evaluates one cell against this session's persistent top-level bindings. */
  async runCell(code: string, options?: ProgramOptions & RunOptions): Promise<Result> {
    if (options?.signal?.aborted) throw new Interrupted()
    if (this.busy) throw new Error("A cell is already running in this session.")
    this.busy = true
    const ctx = this.ctx
    const added = new Map<string, SavedCellBinding>()
    const savedBindings: Array<readonly [string, Binding | undefined]> = []
    try {
      applyCellBindings(ctx, this.hostNames, options?.bindings, savedBindings)
      if (options?.runId !== undefined) {
        this.run.id = options.runId
        ctx.vm.hosts.runId = options.runId
        ctx.vm.hosts.nextID = 0
      }
      const running = new Running(
        this.setup,
        0,
        () => {
          const failed = (error: Diagnostic): Result => ({ ok: false, error, metadata: this.run.metadata })
          if (code.trim().length === 0) return failed({ kind: "ParseError", message: "Code cannot be empty." })
          const id = nextCellId(ctx, this.nextSource)
          const parsed = parseProgram(code, id.name)
          if (!parsed.ok) return failed(parsed.error)
          const outer = [...this.bindingsMap.entries()].map(([name, binding]) => [name, binding.kind] as const)
          try {
            const compiled = compileCell(parsed.source, this.bindingsMap)
            for (const [name, kind] of compiled.declarations) {
              if (this.bindingsMap.has(name)) continue
              const orphan = this.orphans.get(name)?.get(kind)
              added.set(name, { kind, cell: orphan ?? new Cell(kind === "var" ? undefined : HOLE), cellId: id.name })
            }
            for (const [name, binding] of added) this.bindingsMap.set(name, binding)
            const cells = compiled.codes[0]!.upvalNames.map((name) => this.bindingsMap.get(name)!.cell)
            this.nextSource = id.counter
            this.sources.set(id.name, { id: id.name, code, textHash: hash(code), outer })
            ctx.vm.start(parsed.source, compiled.codes, cells)
            return [ctx, this.run] as const
          } catch (error) {
            return failed(normalizeError(error))
          }
        },
        false,
        true,
      )
      return await finishExecution(running.run(options))
    } finally {
      for (const [name, binding] of added) {
        if (this.bindingsMap.get(name) !== binding) continue
        if (binding.cell.v === HOLE) {
          this.bindingsMap.delete(name)
          const orphans = this.orphans.get(name) ?? new Map<CellBindingKind, Cell>()
          orphans.set(binding.kind, binding.cell)
          this.orphans.set(name, orphans)
        } else {
          const orphans = this.orphans.get(name)
          orphans?.delete(binding.kind)
          if (orphans?.size === 0) this.orphans.delete(name)
        }
      }
      restoreCellBindings(ctx, savedBindings)
      ctx.vm.finishCell()
      ctx.logs.length = 0
      this.busy = false
    }
  }

  /** Serializes this session's idle state to a snapshot. Fails with `SuspendError` while a cell runs or over `maxBytes`. */
  save(options?: SuspendOptions): Snapshot {
    checkMaxBytes(options?.maxBytes)
    if (this.busy) {
      throw new SuspendError({ message: "The session can't be saved while a cell is running.", running: [] })
    }
    const limits = this.setup.limits
    let snapshot: Snapshot
    try {
      snapshot = this.ctx.vm.capture({
        limits: {
          timeoutMs: limits.timeoutMs ?? null,
          maxOutputBytes: limits.maxOutputBytes ?? null,
          ...(limits.maxValueDepth === undefined ? {} : { maxValueDepth: limits.maxValueDepth }),
        },
        activeMs: 0,
        metadata: this.run.metadata,
        strict: false,
        session: {
          bindings: this.bindingsMap,
          orphans: this.orphans,
          sources: this.sources,
          nextSource: this.nextSource,
        },
      }).snapshot
    } catch (error) {
      throw new SuspendError({
        message: `The session's state couldn't be saved: ${error instanceof Error ? error.message : String(error)}`,
        running: [],
      })
    }
    if (options?.maxBytes !== undefined) {
      const size = toBytes(snapshot).byteLength
      if (size > options.maxBytes) {
        throw new SuspendError({
          message: `The session's state takes ${size} bytes, more than the ${options.maxBytes}-byte limit, so it couldn't be saved.`,
          running: [],
        })
      }
    }
    return snapshot
  }

  /** Shallow summary of initialized top-level bindings. Never invokes getters or traverses nested values. */
  bindings(): ReadonlyArray<SessionBinding> {
    const entries: Array<SessionBinding> = []
    for (const [name, binding] of this.bindingsMap) {
      if (binding.cell.v === HOLE) continue
      const value = binding.cell.v as Value
      const type = value === null ? "null" : typeofValue(value)
      entries.push({
        name,
        kind: binding.kind,
        type,
        sizeHint: sizeOf(value),
        preview: previewOf(value, type),
        cellId: binding.cellId,
      })
    }
    return entries
  }
}

const nextCellId = (ctx: Interpreter<unknown>, current: number): { readonly counter: number; readonly name: string } => {
  let counter = current + 1
  while (ctx.sources.has(`cell-${counter}`)) counter++
  return { counter, name: `cell-${counter}` }
}

const applyCellBindings = (
  ctx: Interpreter<unknown>,
  hostNames: ReadonlySet<string>,
  bindings: Readonly<Record<string, Json>> | undefined,
  saved: Array<readonly [string, Binding | undefined]>,
): void => {
  if (bindings === undefined) return
  for (const [name, value] of Object.entries(bindings)) {
    if (hostNames.has(name)) continue
    const converted = fromJson(ctx, value)
    saved.push([name, ctx.globalScope.get(name)])
    ctx.globalScope.set(name, { value: converted })
  }
}

const restoreCellBindings = (
  ctx: Interpreter<unknown>,
  saved: ReadonlyArray<readonly [string, Binding | undefined]>,
): void => {
  for (const [name, previous] of saved) {
    if (previous === undefined) ctx.globalScope.delete(name)
    else ctx.globalScope.set(name, previous)
  }
}

const sizeOf = (value: Value): number => {
  if (typeof value === "string") return value.length
  if (value instanceof Arr) return value.items.length
  if (value instanceof MapObj) return value.map.size
  if (value instanceof SetObj) return value.set.size
  if (value instanceof ArrayBufferObj) return value.data.byteLength
  if (value instanceof DataViewObj) return value.view.byteLength
  if (value instanceof Bytes) return value.bytes.byteLength
  return value instanceof Obj ? value.props.size : 0
}

const previewOf = (value: Value, type: string): string => {
  if (typeof value === "string") return JSON.stringify(value.slice(0, 80)) + (value.length > 80 ? "…" : "")
  if (value instanceof Obj) return `[${value.tag}]`
  if (typeof value === "bigint") return value < -(1n << 64n) || value >= 1n << 64n ? "[bigint]" : `${value}n`
  if (typeof value === "object" && value !== null) return `[${type}]`
  return String(value)
}

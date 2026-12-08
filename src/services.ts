// The clock and random services a host gives a run: `Date` and `console.time` read a `ClockService`, and
// `Math.random()` reads a `RandomService` or a seeded xorshift64 generator (matching the Rust implementation).

/**
 * What a run's `Date` and `console.time` read the current time from, in milliseconds since the Unix epoch. Given with
 * `Runtime.make({ clock })` or per-run `{ clock }`; a resumed run reads the runtime's.
 */
export type ClockService = {
  readonly nowMs: () => number
}

/** The system clock, which a run reads by default. */
export class LiveClock implements ClockService {
  nowMs(): number {
    return Date.now()
  }
}

/** A clock that always reads the same time. */
export class FixedClock implements ClockService {
  constructor(readonly ms = 0) {}

  nowMs(): number {
    return this.ms
  }
}

/**
 * A clock that moves only when the host moves it, with `set` or `adjust`: from a host function, between awaits, or
 * from outside the run.
 */
export class TestClock implements ClockService {
  #now: number

  constructor(startMs = 0) {
    this.#now = startMs
  }

  nowMs(): number {
    return this.#now
  }

  /** Sets the time it reads. */
  set(ms: number): void {
    this.#now = ms
  }

  /** Moves the time it reads by `deltaMs`, back when negative. */
  adjust(deltaMs: number): void {
    this.#now += deltaMs
  }
}

/**
 * What a run's `Math.random()` reads instead of its own generator: a number in `[0, 1)` each call. Given with
 * `Runtime.make({ random })` or per-run `{ random }`; a resumed run reads the runtime's.
 */
export type RandomService = {
  readonly next: () => number
}

/** @internal */
export const MAX_U64 = 0xffff_ffff_ffff_ffffn
const TWO_TO_53 = 9007199254740992 // 2 ** 53
const MAX_TIME = 8.64e15

/**
 * ECMA-262 TimeClip: truncates a finite epoch millisecond value within `[-8.64e15, 8.64e15]`, or returns `NaN`.
 * @internal
 */
export const timeClip = (time: number): number => {
  if (!Number.isFinite(time) || Math.abs(time) > MAX_TIME) return Number.NaN
  return Math.trunc(time) + 0
}

/**
 * The state of a seeded run's generator (xorshift64, never 0) for a seed: one SplitMix64 step, so nearby seeds start
 * far apart. Matches `rust/crates/psychoscript/src/services.rs::seeded`.
 * @internal
 */
export const seededState = (seed: number | bigint): bigint => {
  let raw: bigint
  if (typeof seed === "bigint") {
    raw = BigInt.asUintN(64, seed)
  } else {
    if (!Number.isSafeInteger(seed)) {
      throw new RangeError("randomSeed must be a safe integer or a bigint.")
    }
    raw = BigInt.asUintN(64, BigInt(seed))
  }
  let z = (raw + 0x9e37_79b9_7f4a_7c15n) & MAX_U64
  z = ((z ^ (z >> 30n)) * 0xbf58_476d_1ce4_e5b9n) & MAX_U64
  z = ((z ^ (z >> 27n)) * 0x94d0_49bb_1331_11ebn) & MAX_U64
  return (z ^ (z >> 31n)) | 1n
}

/**
 * Advances xorshift64 state by one step and returns `[nextState, value]` with `value` in `[0, 1)`.
 * Matches `rust/crates/psychoscript/src/builtins/string.rs::m_random`.
 * @internal
 */
export const nextRandom = (state: bigint): readonly [bigint, number] => {
  let x = state & MAX_U64
  x ^= (x << 13n) & MAX_U64
  x ^= x >> 7n
  x ^= (x << 17n) & MAX_U64
  return [x, Number(x >> 11n) / TWO_TO_53]
}

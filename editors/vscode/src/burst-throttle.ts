/**
 * Merge a burst of events into at most one run per {@link BURST_INTERVAL_MS}.
 *
 * Replace All, a multi-file refactor, or another extension can open and close
 * hundreds of documents, one event each. Work whose cost grows with the number
 * of open documents must not run per event, or the burst costs the square of
 * its size on the thread every extension shares.
 *
 * This is a throttle, not a debounce: a stream of events that never pauses
 * still runs, and events that arrive slowly (a slow disk, a remote window)
 * are merged too.
 */
export const BURST_INTERVAL_MS = 500;

export class BurstThrottle {
    private timer: ReturnType<typeof setTimeout> | undefined;
    /** Counted from the end of a run, so slow runs leave room for other work. */
    private last_run_end = -Infinity;
    private disposed = false;

    /** `run` must read current state: one run stands for every merged event. */
    constructor(
        private readonly run: () => void,
        private readonly interval_ms = BURST_INTERVAL_MS,
    ) {}

    /** Run at once if the interval has passed since the last run; otherwise once when it has. */
    request(): void {
        if (this.disposed || this.timer !== undefined) return;
        const wait = this.last_run_end + this.interval_ms - performance.now();
        if (wait <= 0) {
            this.run_now();
        } else {
            this.timer = setTimeout(() => this.run_now(), wait);
        }
    }

    /** Run at once, in place of any waiting run. */
    run_now(): void {
        if (this.disposed) return;
        this.cancel();
        try {
            this.run();
        } finally {
            this.last_run_end = performance.now();
        }
    }

    /** Run at once if a run is waiting. */
    flush(): void {
        if (this.timer !== undefined) this.run_now();
    }

    dispose(): void {
        this.disposed = true;
        this.cancel();
    }

    private cancel(): void {
        if (this.timer !== undefined) clearTimeout(this.timer);
        this.timer = undefined;
    }
}

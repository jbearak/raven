/**
 * Whether a date or date-time shows a query, without `Intl` per cell (Find
 * in grid, `find.ts`).
 *
 * `formatTimestamp` prints `YYYY-MM-DD HH:MM:SS[.fff[fff]]` in the column's
 * zone and takes 3 to 4 µs. The zone only shifts the clock, so with the
 * shift known a cell is arithmetic: a day, a second of that day, and a
 * fraction. Each distinct day and second is then tested once per query.
 *
 * **The shift comes from `formatTimestamp` itself**, read at every UTC
 * midnight and noon the data comes near ({@link ZoneClock}). It is used for
 * an instant only when the half day around it starts and ends with the same
 * shift; a half day with a change is formatted cell by cell. That relies on
 * no zone changing its offset twice within 12 hours; the closest two
 * changes in the time zone database (1900 on) are a week apart. Outside 1900
 * to 2100 every cell is formatted.
 */
import { formatTimestamp, timestampFormatter } from './display-format';

const DAY_S = 86_400;
const HALF_DAY_S = 43_200;
const FROM_S = Date.UTC(1900, 0, 1) / 1000;
const TO_S = Date.UTC(2100, 0, 1) / 1000;

/** Added to a stored shift, so that 0 means "not read yet". */
const STORED = 1_000_000;
/** Zones whose shifts are kept (up to 0.6 MB each), across queries: the
 *  user types, and each keystroke searches again. */
const MAX_ZONES = 16;
const clocks = new Map<string, ZoneClock>();

/** The wall clock of one zone. */
export class ZoneClock {
    /** The shifts read so far, by half day since 1900; undefined for UTC,
     *  which needs none. */
    private readonly shifts: Int32Array | undefined;

    private constructor(private readonly zone: string) {
        this.shifts = timestampFormatter(zone).zone === 'UTC'
            ? undefined : new Int32Array((TO_S - FROM_S) / HALF_DAY_S + 1);
    }

    static of(zone: string): ZoneClock {
        let clock = clocks.get(zone);
        if (!clock) {
            if (clocks.size >= MAX_ZONES) clocks.clear();
            clocks.set(zone, clock = new ZoneClock(zone));
        }
        return clock;
    }

    /** Seconds from UTC to the wall clock at `utc` (whole seconds since the
     *  epoch), or undefined when the cell must be formatted. */
    shift(utc: number): number | undefined {
        if (!(utc >= FROM_S && utc < TO_S)) return undefined;
        const { shifts } = this;
        if (!shifts) return 0;
        const h = Math.floor((utc - FROM_S) / HALF_DAY_S);
        const start = shifts[h] || this.read(shifts, h);
        const end = shifts[h + 1] || this.read(shifts, h + 1);
        return start === end ? start - STORED : undefined;
    }

    private read(shifts: Int32Array, h: number): number {
        const utc = FROM_S + h * HALF_DAY_S;
        const { text } = formatTimestamp(utc * 1000, 0, this.zone, 0);
        const wall = Date.parse(`${text.replace(' ', 'T')}Z`) / 1000;
        return shifts[h] = wall - utc + STORED;
    }
}

/** Days the day table covers: 1900 to 2100, and a day on each side for the
 *  shift. */
const FIRST_DAY = FROM_S / DAY_S - 1;
const DAY_COUNT = (TO_S - FROM_S) / DAY_S + 2;

const TWO = Array.from({ length: 100 }, (_, i) => String(i).padStart(2, '0'));

function dayText(day: number): string {
    return new Date(day * DAY_S * 1000).toISOString().slice(0, 10);
}

function clockText(second: number): string {
    return `${TWO[Math.floor(second / 3600)]}:${TWO[Math.floor(second / 60) % 60]}:${TWO[second % 60]}`;
}

/** One query over date-times. Its tables are shared by every column. */
export class TimeQuery {
    /** Around the query's one space; undefined without a space, when the
     *  query lies in the date or in the time. */
    private readonly split: { date: string; clock: string } | undefined;
    /** 1 yes, 2 no, 0 not tested yet. */
    private readonly days = new Uint8Array(DAY_COUNT);
    private readonly seconds = new Uint8Array(DAY_S);

    private constructor(private readonly needle: string) {
        const at = needle.indexOf(' ');
        this.split = at < 0 ? undefined : { date: needle.slice(0, at), clock: needle.slice(at + 1) };
    }

    /** Undefined when no date-time of a four-digit year contains `needle`. */
    static parse(needle: string): TimeQuery | undefined {
        return /^[-0-9]* ?[0-9:]*\.?[0-9]*$/.test(needle) ? new TimeQuery(needle) : undefined;
    }

    /**
     * Whether the wall-clock instant shows the query. `wall` is whole
     * seconds, `micros` the rest, and `digits` the fraction digits shown
     * (0, 3 or 6). `wall` is an instant {@link ZoneClock.shift} knew.
     */
    test(wall: number, micros: number, digits: number): boolean {
        const day = Math.floor(wall / DAY_S);
        const onDay = this.day(day);
        // Without a space either part can hold it; with one, both must.
        if (this.split ? !onDay : onDay) return onDay;
        const second = wall - day * DAY_S;
        if (digits === 0) return this.second(second);
        const fraction = String(micros).padStart(6, '0').slice(0, digits);
        return this.inClock(`${clockText(second)}.${fraction}`);
    }

    /** Whether the date `day` (days since 1970) shows the query. Undefined
     *  outside the table: format it. */
    showsDate(day: number): boolean | undefined {
        if (this.split) return false;
        return day >= FIRST_DAY && day < FIRST_DAY + DAY_COUNT ? this.day(day) : undefined;
    }

    private day(day: number): boolean {
        const i = day - FIRST_DAY;
        if (this.days[i] === 0) {
            const text = dayText(day);
            this.days[i] = (this.split ? text.endsWith(this.split.date) : text.includes(this.needle)) ? 1 : 2;
        }
        return this.days[i] === 1;
    }

    private second(second: number): boolean {
        if (this.seconds[second] === 0) this.seconds[second] = this.inClock(clockText(second)) ? 1 : 2;
        return this.seconds[second] === 1;
    }

    private inClock(text: string): boolean {
        return this.split ? text.startsWith(this.split.clock) : text.includes(this.needle);
    }
}

import * as vscode from 'vscode';
import { isPositron } from '../r-console-activation';
import { R_CONSOLE_FEATURE, refuse_in_restricted_mode } from '../workspace-trust';

/**
 * Sending code to Positron's own R console.
 *
 * Positron gives extensions a global `acquirePositronApi()`. Its
 * `runtime.executeCode` shows the console and runs the code in the R console
 * the user has in front, else the newest one, else a new one on Positron's
 * preferred R. It queues the code while that session is starting or busy, and
 * handles incomplete code as for Positron's own Cmd+Enter.
 *
 * Only the calls used here are declared. Checked against Positron 2026.11.1
 * (`out/positron-dts/positron.d.ts` in the app).
 */

type ExecutionObserver = {
    onStarted?: () => void;
    onFailed?: (error: Error) => void;
    onFinished?: () => void;
};

type PositronSession = {
    metadata: { sessionId: string; sessionMode: string; createdTimestamp?: number };
    runtimeMetadata: { languageId: string };
};

type PositronRuntime = {
    executeCode(
        languageId: string,
        code: string,
        focus: boolean,
        allowIncomplete?: boolean,
        mode?: undefined,
        errorBehavior?: undefined,
        observer?: ExecutionObserver,
        sessionId?: string,
    ): Thenable<unknown>;
    getPreferredRuntime(languageId: string): Thenable<unknown>;
    getForegroundSession(): Thenable<PositronSession | undefined>;
    getActiveSessions(): Thenable<PositronSession[]>;
    restartSession(sessionId: string): Thenable<unknown>;
};

/** Whether this editor has a Positron console to send to. */
export function has_positron_console(): boolean {
    return isPositron();
}

function positron_runtime(): PositronRuntime {
    const acquire = (globalThis as { acquirePositronApi?: () => { runtime: PositronRuntime } | undefined })
        .acquirePositronApi;
    const api = acquire?.();
    if (!api) throw new Error("this isn't Positron, or its extension API is unavailable");
    return api.runtime;
}

function message_of(err: unknown): string {
    return err instanceof Error ? err.message : String(err);
}

function report_not_sent(err: unknown): void {
    const CHOOSE = 'Choose R Console';
    void vscode.window
        .showErrorMessage(`Raven: couldn't send code to Positron's R console (${message_of(err)}).`, CHOOSE)
        .then((choice) => {
            if (choice === CHOOSE) void vscode.commands.executeCommand('raven.chooseRConsole');
        });
}

/**
 * How long a send waits for the R it had to start, so that code R never starts
 * on (incomplete, or R is stuck) doesn't hold up later sends for good.
 */
const START_TIMEOUT_MS = 15_000;

/**
 * Sends `code` to Positron's R console, in session `session_id` if given.
 * Returns false, after telling the user, if it can't be sent.
 *
 * Doesn't wait for the code: `executeCode` settles when R has finished
 * running it, and rejects when the code itself fails, which the console
 * shows. Only a rejection before R started on the code is a failed send.
 *
 * If no R console is open it does wait for R to start on the code, because a
 * second `executeCode` made while the first is starting R overtakes it. Sends
 * are queued (`with_send_queue`), so the next one waits too.
 *
 * Sends nothing in Restricted Mode (see `workspace-trust.ts`).
 */
export async function send_to_positron(
    code: string,
    observer: ExecutionObserver = {},
    session_id?: string,
): Promise<boolean> {
    if (refuse_in_restricted_mode(R_CONSOLE_FEATURE)) return false;
    try {
        const runtime = positron_runtime();
        const starts_r = (await current_r_session(runtime)) === undefined;
        if (starts_r && !(await runtime.getPreferredRuntime('r'))) {
            throw new Error("Positron hasn't found an R installation; if it is still starting, try again in a moment");
        }
        let reached_r = false;
        let sent = true;
        const begun = new Promise<void>((resolve) => {
            const reached = () => {
                reached_r = true;
                resolve();
            };
            runtime.executeCode('r', code, false, false, undefined, undefined, {
                onStarted: () => {
                    reached();
                    observer.onStarted?.();
                },
                onFailed: (error) => {
                    reached();
                    observer.onFailed?.(error);
                },
                onFinished: () => observer.onFinished?.(),
            }, session_id).then(() => resolve(), (err) => {
                if (!reached_r) {
                    sent = false;
                    report_not_sent(err);
                }
                resolve();
            });
        });
        if (starts_r) {
            let timer: ReturnType<typeof setTimeout> | undefined;
            await Promise.race([begun, new Promise<void>((resolve) => { timer = setTimeout(resolve, START_TIMEOUT_MS); })]);
            clearTimeout(timer);
        }
        return sent;
    } catch (err) {
        report_not_sent(err);
        return false;
    }
}

/** The R console session Positron would run code in, or undefined if none is open. */
async function current_r_session(runtime: PositronRuntime): Promise<string | undefined> {
    const is_r_console = (s: PositronSession | undefined): s is PositronSession =>
        s?.runtimeMetadata.languageId === 'r' && s.metadata.sessionMode === 'console';
    const foreground = await runtime.getForegroundSession();
    if (is_r_console(foreground)) return foreground.metadata.sessionId;
    const newest = (await runtime.getActiveSessions())
        .filter(is_r_console)
        .sort((a, b) => (b.metadata.createdTimestamp ?? 0) - (a.metadata.createdTimestamp ?? 0))[0];
    return newest?.metadata.sessionId;
}

/**
 * Sends `code`, and restarts the R session it ran in once it has finished
 * without an error, whichever session is in front by then. After an error the
 * session is left as it is, with the error in the console. Returns as
 * `send_to_positron` does.
 */
export async function send_to_positron_then_restart(code: string): Promise<boolean> {
    let failed = false;
    let session_id: string | undefined;
    try {
        session_id = await current_r_session(positron_runtime());
    } catch {
        // `send_to_positron` reports why Positron can't be reached.
    }
    let session = Promise.resolve(session_id);
    const restart = async () => {
        const id = await session;
        if (id !== undefined) await positron_runtime().restartSession(id);
    };
    return send_to_positron(code, {
        onStarted: () => {
            // Positron started a session for the code and put it in front.
            if (session_id === undefined) session = current_r_session(positron_runtime());
        },
        onFailed: () => { failed = true; },
        onFinished: () => {
            if (failed) return;
            restart().catch((err) => {
                void vscode.window.showErrorMessage(`Raven: couldn't restart R in Positron (${message_of(err)}).`);
            });
        },
    }, session_id);
}

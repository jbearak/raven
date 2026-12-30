import * as vscode from 'vscode';
import { isPositron } from '../r-console-activation';
import { R_CONSOLE_FEATURE, refuse_in_restricted_mode } from '../workspace-trust';

/**
 * Sending code to Positron's own R console.
 *
 * Positron gives extensions a global `acquirePositronApi()`. Its
 * `runtime.executeCode` shows the console, runs the code in the R session the
 * user has in front (else the newest R console), and queues it while that
 * session is starting or busy. Positron also handles incomplete code, as for
 * its own Cmd+Enter. With no R session `executeCode` would start one, but a
 * second call made meanwhile overtakes the first, so `ensure_r_session` starts
 * it before any code is sent.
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
    getPreferredRuntime(languageId: string): Thenable<{ runtimeId: string; runtimeName: string } | undefined>;
    startLanguageRuntime(runtimeId: string, sessionName: string): Thenable<unknown>;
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
 * Sends `code` to Positron's R console, in session `session_id` if given.
 * Returns false, after telling the user, if it can't be sent.
 *
 * Doesn't wait for the code: `executeCode` settles when R has finished
 * running it, and rejects when the code itself fails, which the console
 * shows. Only a rejection before R started on the code is a failed send.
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
        await ensure_r_session(runtime);
        let reached_r = false;
        runtime.executeCode('r', code, false, false, undefined, undefined, {
            onStarted: () => {
                reached_r = true;
                observer.onStarted?.();
            },
            onFailed: (error) => {
                reached_r = true;
                observer.onFailed?.(error);
            },
            onFinished: () => observer.onFinished?.(),
        }, session_id).then(undefined, (err) => {
            if (!reached_r) report_not_sent(err);
        });
        return true;
    } catch (err) {
        report_not_sent(err);
        return false;
    }
}

/** The R console session Positron would run code in, chosen as it chooses. */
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

/** Starts R, on the installation Positron prefers, if no R console is open. */
async function ensure_r_session(runtime: PositronRuntime): Promise<void> {
    if (await current_r_session(runtime)) return;
    const r = await runtime.getPreferredRuntime('r');
    if (!r) {
        throw new Error("Positron hasn't found an R installation; if it is still starting, try again in a moment");
    }
    await runtime.startLanguageRuntime(r.runtimeId, r.runtimeName);
}

/**
 * Sends `code`, and restarts the R session it ran in once it has finished
 * without an error. After an error the session is left as it is, with the
 * error in the console. Returns as `send_to_positron` does.
 */
export async function send_to_positron_then_restart(code: string): Promise<boolean> {
    let failed = false;
    let session_id: string | undefined;
    const restart = async () => {
        const runtime = positron_runtime();
        const id = session_id ?? await current_r_session(runtime);
        if (id !== undefined) await runtime.restartSession(id);
    };
    try {
        session_id = await current_r_session(positron_runtime());
    } catch {
        // `send_to_positron` reports why Positron can't be reached.
    }
    return send_to_positron(code, {
        onFailed: () => { failed = true; },
        onFinished: () => {
            if (failed) return;
            restart().catch((err) => {
                void vscode.window.showErrorMessage(`Raven: couldn't restart R in Positron (${message_of(err)}).`);
            });
        },
    }, session_id);
}

import * as assert from 'assert';
import * as vscode from 'vscode';
import {
    resolve_program,
    _clear_validation_state_for_test,
    _set_validator_for_test,
    _set_extension_context_for_test,
    _reset_console_choice_for_test,
    _session_choice_for_test,
} from '../../send-to-r/r-terminal-manager';

/**
 * Build a minimal ExtensionContext-shaped stub backed by an in-memory map.
 *
 * The bundled extension stores its own `extension_context` from its own
 * inlined copy of `r-terminal-manager`; the test runner imports a SEPARATE
 * compiled copy from `out/`, whose module-level `extension_context` is
 * never set by activation. Rather than leaking the real ExtensionContext
 * through the public extension API, give the test copy a hermetic in-memory
 * context per suite — every persistence assertion is then isolated from
 * the bundle's actual globalState.
 */
function make_fake_context(): vscode.ExtensionContext {
    const store = new Map<string, unknown>();
    const globalState = {
        get: <T>(key: string, defaultValue?: T) =>
            (store.has(key) ? (store.get(key) as T) : defaultValue) as T | undefined,
        update: async (key: string, value: unknown) => {
            if (value === undefined) store.delete(key);
            else store.set(key, value);
        },
        keys: () => Array.from(store.keys()),
        setKeysForSync: () => {},
    };
    // Cast through unknown — only globalState is exercised by the manager.
    return { globalState } as unknown as vscode.ExtensionContext;
}

suite('rTerminal.program shell-validated fallback', () => {
    const original_show_warning = vscode.window.showWarningMessage;
    let warnings: { message: string; items: string[] }[] = [];
    let warning_response: string | undefined = undefined;
    let validator_calls: string[] = [];
    let original_program: string | undefined;

    suiteSetup(() => {
        original_program = vscode.workspace
            .getConfiguration('raven.rTerminal')
            .inspect<string>('program')?.globalValue;
    });

    setup(async () => {
        warnings = [];
        warning_response = undefined;
        validator_calls = [];
        // Replace the warning popup with a recorder; the test sets
        // `warning_response` to control which button the prompt "clicks".
        // Cast through `any`: showWarningMessage has many overloads that
        // are awkward to satisfy structurally.
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        (vscode.window as any).showWarningMessage = (msg: string, ...items: string[]) => {
            warnings.push({ message: msg, items });
            return Promise.resolve(warning_response);
        };
        // Fresh hermetic context per test so persistence asserts cleanly.
        _set_extension_context_for_test(make_fake_context());
        await _clear_validation_state_for_test();
        _reset_console_choice_for_test();
    });

    teardown(async () => {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        (vscode.window as any).showWarningMessage = original_show_warning;
        _set_validator_for_test(null);
        await _clear_validation_state_for_test();
        _set_extension_context_for_test(null);
        _reset_console_choice_for_test();
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', original_program, vscode.ConfigurationTarget.Global);
    });

    test('R configured: returns R, no validation, no prompt', async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'R', vscode.ConfigurationTarget.Global);
        _set_validator_for_test(async (name) => {
            validator_calls.push(name);
            return false;
        });
        assert.strictEqual(await resolve_program(), 'R');
        assert.deepStrictEqual(validator_calls, []);
        assert.deepStrictEqual(warnings, []);
    });

    test('shell finds program: returns it, persists, never re-validates', async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'radian', vscode.ConfigurationTarget.Global);
        _set_validator_for_test(async (name) => {
            validator_calls.push(name);
            return true;
        });
        assert.strictEqual(await resolve_program(), 'radian');
        assert.strictEqual(await resolve_program(), 'radian');
        assert.deepStrictEqual(validator_calls, ['radian'], 'second call hits persisted state');
        assert.deepStrictEqual(warnings, []);
    });

    test("shell does not find program, user switches to Raven's console: updates the setting and returns it", async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'arf', vscode.ConfigurationTarget.Global);
        _set_validator_for_test(async () => false);
        const switch_label = "Switch to Raven's console";
        warning_response = switch_label;

        assert.strictEqual(await resolve_program(), 'raven');
        assert.strictEqual(warnings.length, 1);
        assert.match(warnings[0].message, /'arf' was not found/);
        assert.ok(warnings[0].items.includes(switch_label));
        assert.ok(warnings[0].items.includes('Keep'));

        const after = vscode.workspace.getConfiguration('raven.rTerminal').get<string>('program');
        assert.strictEqual(after, 'raven');
        assert.strictEqual(_session_choice_for_test(), 'raven', "later sends reuse Raven's console without asking again");
    });

    test('user picks Keep: subsequent launches re-validate but do not re-prompt', async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'arf', vscode.ConfigurationTarget.Global);
        let validator_count = 0;
        _set_validator_for_test(async () => { validator_count++; return false; });
        warning_response = 'Keep';

        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(validator_count, 3, 'validator runs every call until success persists');
        assert.strictEqual(warnings.length, 1, 'prompt only once per session after Keep');
    });

    test('mid-session install: validator flips to true, success persists, prompt does not recur', async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'arf', vscode.ConfigurationTarget.Global);
        let installed = false;
        let validator_count = 0;
        _set_validator_for_test(async () => { validator_count++; return installed; });
        warning_response = 'Keep';

        // Initial launch: not installed yet, user picks Keep.
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(warnings.length, 1);

        // User installs `arf` in another window during the session.
        installed = true;

        // Next launch re-validates, succeeds, persists. No prompt.
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(warnings.length, 1, 'no second prompt');

        // Subsequent launches short-circuit on persisted success.
        const before = validator_count;
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(validator_count, before, 'persisted success skips validator');
    });

    test('user dismisses prompt: behaves like Keep (suppressed this session)', async () => {
        await vscode.workspace
            .getConfiguration('raven.rTerminal')
            .update('program', 'arf', vscode.ConfigurationTarget.Global);
        _set_validator_for_test(async () => false);
        warning_response = undefined; // simulates closing the toast without picking

        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(await resolve_program(), 'arf');
        assert.strictEqual(warnings.length, 1, 'no reprompt within session after dismiss');
    });
});

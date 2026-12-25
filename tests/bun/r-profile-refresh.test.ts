/**
 * The R startup profile on disk is this extension version's at every R
 * terminal launch. All VS Code windows share the file, so an older one can
 * come from the previous extension version, or from a window still running it
 * after an update. Driven through the real terminal manager with an
 * in-memory `vscode` (see `_helpers/fake-vscode-terminals.ts`).
 */
import { afterAll, afterEach, beforeEach, expect, mock, test } from 'bun:test';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { make_fake_vscode } from './_helpers/fake-vscode-terminals';

const fake = make_fake_vscode();
mock.module('vscode', () => fake.module);

const rtm = await import('../../editors/vscode/src/send-to-r/r-terminal-manager');
const { generate_profile_source } = await import('../../editors/vscode/src/plot/r-bootstrap-profile');

const storage = fs.mkdtempSync(path.join(os.tmpdir(), 'raven-profile-refresh-'));
const profile = path.join(storage, 'r-profile.R');
const context = {
    subscriptions: [] as { dispose(): unknown }[],
    globalStorageUri: { fsPath: storage },
    globalState: { get: () => undefined, update: async () => undefined, keys: () => [] },
};
const plot_services = {
    ensureStarted: async () => true,
    server: { port: 4242, token: 'token', markSessionEnded: () => undefined },
};

/** Opens a new R terminal and returns the profile its R would load. */
async function launch(): Promise<string> {
    rtm._dispose_cached_r_terminal_for_test();
    const terminal = await rtm.get_or_create_terminal_for('R');
    const env = (terminal.creationOptions as { env: Record<string, string> }).env;
    return fs.readFileSync(env.R_PROFILE_USER, 'utf8');
}

beforeEach(() => {
    fake.reset();
    rtm._set_validator_for_test(async () => true);
    rtm.register_r_terminal(context as never, plot_services as never, () => ({ configured: undefined, bundled: '/ext/bin/raven' }));
});

afterEach(() => {
    for (const d of context.subscriptions.splice(0)) d.dispose();
    rtm._dispose_cached_r_terminal_for_test();
    rtm._set_validator_for_test(null);
});

afterAll(() => {
    fs.rmSync(storage, { recursive: true, force: true });
});

test("an earlier version's profile is replaced before R starts, on every launch", async () => {
    fs.writeFileSync(profile, '# from an older version\n');
    expect(await launch()).toBe(generate_profile_source());

    // A window still running the older version launches R in between.
    fs.writeFileSync(profile, '# from an older version\n');
    expect(await launch()).toBe(generate_profile_source());
});

test('a profile that is already current is not rewritten', async () => {
    await launch();
    const before = fs.statSync(profile);
    expect(await launch()).toBe(generate_profile_source());
    const after = fs.statSync(profile);
    expect([after.ino, after.mtimeMs]).toEqual([before.ino, before.mtimeMs]);
});

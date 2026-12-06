import { expect, test } from "bun:test";

import {
  getInitializationOptions,
  type RavenConfigurationInspection,
  type RavenWorkspaceConfiguration,
} from "../../editors/vscode/src/initializationOptions";

function createMockConfig(
  configuredSettings: Map<string, unknown>,
): RavenWorkspaceConfiguration {
  return {
    get<T>(key: string, defaultValue?: T): T | undefined {
      const value = configuredSettings.get(key) as T | undefined;
      return value !== undefined ? value : defaultValue;
    },
    inspect<T>(key: string): RavenConfigurationInspection<T> | undefined {
      const value = configuredSettings.get(key);
      if (value !== undefined) {
        return { globalValue: value as T };
      }
      return undefined;
    },
  };
}

// The server reads `workspaceTrusted` from the client layer to decide whether
// it may run workspace code (renv/activate.R, the workspace .Rprofile in help
// lookups) and honor executable paths from raven.toml.

test("workspaceTrusted is sent as false in an untrusted workspace", () => {
  const options = getInitializationOptions(
    createMockConfig(new Map()),
    undefined,
    false,
  );
  expect(options.workspaceTrusted).toBe(false);
});

test("workspaceTrusted is sent as true in a trusted workspace", () => {
  const options = getInitializationOptions(
    createMockConfig(new Map()),
    true,
    true,
  );
  expect(options.workspaceTrusted).toBe(true);
});

test("workspaceTrusted is omitted when the caller does not supply it", () => {
  // The server treats an absent flag as trusted (CLI, other editors).
  const options = getInitializationOptions(createMockConfig(new Map()));
  expect("workspaceTrusted" in options).toBe(false);
});

test("a raven.workspaceTrusted setting cannot inject the trust signal", () => {
  // Trust comes from VS Code, never from a configuration value.
  const options = getInitializationOptions(
    createMockConfig(new Map<string, unknown>([["workspaceTrusted", true]])),
    undefined,
    false,
  );
  expect(options.workspaceTrusted).toBe(false);
});

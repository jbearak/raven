# R console

[Docs](README.md) › R session (VS Code)

Run R inside VS Code and send code to it from the editor.

| You do | Raven does |
|---|---|
| Put the cursor in a pipe chain and press `Cmd+Enter` (`Ctrl+Enter` on Windows/Linux) | Sends the whole multi-line statement to R |
| Select some lines and press `Cmd+Enter` | Sends exactly the selection |
| Press `Shift+Cmd+Enter` in an `.R` file | Runs `source("file.R", echo = TRUE)` |
| Call `plot(1:10)` or `View(df)` in the console | Opens Raven's [plot viewer](plot-viewer.md) or [data viewer](data-viewer.md) |

<a id="r-terminal-profile"></a>
<a id="open-an-r-terminal"></a>

## Open the console

The first time you send code in a session, Raven asks where to send it. A menu titled "Send R code to" lists the consoles you have, with the recommended ones first:

| Menu item | Shown when | Why pick it |
|---|---|---|
| arf | [arf](https://github.com/eitsupi/arf) is on your shell's PATH. | Raven recommends it. arf is a separate project devoted to the R console, while Raven's own console is one part of a larger extension. `plot()` and `View()` still open Raven's viewers. |
| vscode-R | The vscode-R (REditorSupport) extension is installed. | You already use vscode-R's R terminal, or want its workspace, htmlwidget, and Shiny viewers. Raven sends the code to that terminal. |
| Raven's R console | Always. | You don't have arf, or you want the [debugger](debugger.md), which works only here. [Raven's console](#ravens-console) comes with the extension and needs only R. |
| R command line | Always. | You want plain R, as when you type `R` in a shell. |
| radian | [radian](https://github.com/randy3k/radian) is on your shell's PATH. | You already use radian. |

Then pick **This session** to use that console until you close or reload the window, or **All sessions** to save it in your user settings as `raven.rTerminal.program`. Press Escape at either step to cancel the send. Nothing runs and the cursor stays where it was.

If you don't have arf yet, its README has the [install steps](https://github.com/eitsupi/arf#installation), such as `brew install arf` on macOS and Linux or `winget install --id eitsupi.arf` on Windows. Raven looks for arf and radian once per session, when you first need a console and not while the extension loads. After you install one, reload the window or open it from the terminal profile dropdown. On Windows, restart VS Code instead.

Every command that sends code asks this way: Run Line or Selection, the chunk commands, Source File, the [quick inspection commands](#quick-inspection-commands), and the [package commands](r-package-dev.md) that run in your console. The console opens in VS Code's terminal panel when you send code and none is running.

You can also open a console yourself from the terminal panel's profile dropdown:

| Profile | Opens |
|---|---|
| **R** | The console you chose or set. If you haven't chosen one yet, the same menu appears, without vscode-R. It also appears if you chose vscode-R, which Raven can't open from here. |
| **R (arf)** | arf |
| **R (Raven)** | [Raven's console](#ravens-console) |
| **R (plain)** | Plain R, as when you type `R` in a shell |
| **R (radian)** | radian |

VS Code always lists all of them, so Raven tells you if you open arf or radian without having it. To hide a profile you don't use, set its name to `null` in VS Code's `terminal.integrated.profiles.osx` (or `.linux` or `.windows`) setting, for example `"R (radian)": null`.

> [!NOTE]
> In Positron, Raven leaves R sessions to Positron and turns off its R console, its send-code commands, and its plot and data viewers. To use them anyway, set `raven.rConsole.activation` to `"enabled"`. See [Coexistence](coexistence.md#the-ravenrconsoleactivation-setting).

> [!NOTE]
> In an untrusted workspace (VS Code's Restricted Mode), Raven starts no R console and sends no code to one. R started in a workspace reads that workspace's `.Rprofile` and `.Renviron`, which can activate the project's renv library or run any other code. Instead of running, the send-code and chunk commands, the quick inspection commands, Choose R Console, and the R terminal profiles show a message with a Manage Workspace Trust button. The Send to R menu in the editor title bar is hidden. Once you trust the workspace, they work without a reload.

### Which console your code goes to

If no R console is open, Raven opens the one you chose, or asks. If you have R consoles open, code goes to the one you used last: the one you last clicked into, or a newer one you've opened since. It doesn't matter which program it runs or how you opened it, so you can open **R (arf)** from the dropdown and send code to it without choosing it anywhere. Raven never asks while a console is open.

This covers the consoles Raven opens, including one the [debugger](debugger.md) opened. If you chose vscode-R, code always goes to vscode-R instead. To send code to an R you started yourself, use the [Terminal submenu](#editor-toolbar).

<a id="choosing-the-r-program"></a>

### Choose a console

To change your choice, run **Raven: Choose R Console** from the Command Palette, or pick **Choose R Console** at the bottom of the editor toolbar's `▶` menu. It opens the [same menu](#open-the-console), and Escape changes nothing. Consoles that are already running keep running. The next send goes to a terminal running the console you picked, and Raven opens one if none is running. After that, code again goes to [the console you used last](#which-console-your-code-goes-to).

To skip the menu, set `raven.rTerminal.program` to the console Raven should open when none is open:

| Value | Console |
|-------|-------------|
| `ask` (default) | Ask the first time you send code in each session. |
| `auto` | Don't ask. Use arf if it's installed, otherwise Raven's console. It never picks vscode-R; set `vscode-R` for that. |
| `arf` | Rust-based R console with syntax highlighting, fuzzy history search (`Ctrl+R`), interactive help, and rig integration |
| `vscode-R` | vscode-R's R terminal; see [Send to vscode-R](#send-to-vscode-r) |
| `raven` | [Raven's console](#ravens-console) |
| `R` | Plain R, as when you type `R` in a shell |
| `radian` | Python-based R console with syntax highlighting, multiline editing, and mouse support |

Once the debugger has opened Raven's console, your code goes there too, unless you chose vscode-R. To go back to another console, click its terminal.

A choice made for this session wins over the setting, so **Raven: Choose R Console** can switch consoles without changing your settings. arf and radian must be on your PATH. Raven's console needs only R itself.

If you set `raven.rTerminal.program` to `arf` or `radian`, Raven checks your PATH for it on macOS and Linux until it has found it once, and offers to switch to its own console if it isn't there. The switch lasts for the rest of the session. Raven also saves `raven` in your user settings when the missing console came from there, but never changes a workspace setting.

The terminals have the same names as their profiles: `R (arf)`, `R (Raven)`, `R (plain)`, and `R (radian)`. The [debugger](debugger.md) always uses Raven's console. It opens one if none is running, and doesn't change your choice.

### Send to vscode-R

When you choose vscode-R, Raven hands the code to vscode-R's own run command, which sends it to vscode-R's R terminal and opens one if needed. vscode-R's `r.bracketedPaste` setting decides how the code is typed in; Raven's `raven.sendToR.sendMethod` doesn't apply. From there vscode-R handles the code as if you'd sent it with its own commands: recent versions may ask where to run it (an Interactive session or an R terminal), and may wait for their session watcher to attach before sending.

vscode-R sends to a terminal named `R` or `R Interactive`, so it doesn't pick Raven's terminals by name. With vscode-R's `r.alwaysUseActiveTerminal` on, it sends to whichever terminal is active. When that is one of Raven's, Raven first brings vscode-R's own terminal forward, and has vscode-R open one if there is none. If that doesn't work, Raven sends nothing and says so. When vscode-R's `r.interactive.executionTarget` is `interactive`, vscode-R never sends to a terminal, so Raven leaves the terminals alone. If you cancel vscode-R's question about where to run the code, nothing is sent and Raven leaves the cursor where it is.

Raven's plot viewer, data viewer, and debugger work only in terminals Raven opens. `plot()` and `View()` in vscode-R's terminal go to vscode-R's viewers. To have both extensions' `Cmd+Enter` behave the way you expect, see [Cmd+Enter next to vscode-R](coexistence.md#cmdenter-next-to-vscode-r).

## Raven's console

Raven has its own console so that you can send code without installing anything else, and because the [debugger](debugger.md) needs one it can control. For everyday work Raven recommends arf; see [its README](https://github.com/eitsupi/arf#readme) for how it works. The rest of this section is about Raven's console only.

Raven's console runs the same R you get by typing `R` in a terminal: the one on your `PATH`, or `R_HOME` if you set it. On Windows, where the installer doesn't put R on `PATH`, it also finds the R recorded in the registry; it needs R 4.2 or later there. It loads that installation's R library into its own process and drives R's own read–eval–print loop. Everything R does at its prompt works as usual: autoprinting, `.Last.value`, `browser()`, `readline()`, `menu()`, error recovery, and your `.Rprofile` and `.Renviron`. If the console can't embed your R (for example, R built without `--enable-R-shlib`), it says why in one line and starts plain R instead, so you always get a working session.

### Editing

- Syntax highlighting as you type, using the same R grammar as Raven's language server. The bracket at the cursor and its match are underlined.
- Multi-line editing. Enter runs your input when R's own parser says it is complete, and starts a new, indented line when it isn't, for example after `function(x) {`, `data.frame(a = 1,` or a trailing `|>`, just as in plain R. R reports a syntax error rather than leaving you stuck in continuation lines. `Alt+Enter` always inserts a newline. Arrow keys move between lines.
- History is kept across sessions in one file that every project shares (`~/Library/Application Support/raven/console_history` on macOS, `~/.local/share/raven/console_history` on Linux, `%APPDATA%\raven\console_history` on Windows). Up and Down step through earlier entries from every folder, and a multi-line entry comes back whole. `Ctrl+R` searches all of history for text you type.
- As you type, a suggestion from history appears dimmed and underlined; press → to accept it. It comes only from entries typed while R's working directory was the one it is now, so it changes when you call `setwd()`, and a folder does not share its parent's entries. When nothing typed in this folder matches, nothing is suggested. A suggestion stops at the end of the line. For a multi-line entry, each later line is suggested when you reach it, as long as what you have typed, indentation included, still matches the entry.
- The folder of each entry is kept in a second file beside the history file, `console_history.folders`, which holds the entries' text too. Entries saved before Raven kept folders have none: they are not suggested in any folder until you type them again, though Up, Down and `Ctrl+R` still find them. To delete your saved history, close every console and delete both files.
- On macOS and Linux only you can read the two history files: Raven creates them with mode `0600` and removes read access for other users from existing ones. If a history file is owned by another user, or is not a regular file (such as `/dev/null`), the console keeps history in memory for that session.
- Emacs-style key bindings by default; set `raven.console.editMode` to `vi` for vi-style bindings. [Console key bindings](console-key-bindings.md) explains the two styles and lists their keys.
- `Ctrl+C` clears the line you're editing, or interrupts R while it runs. At a `+` continuation line it abandons the unfinished expression, and at a `readline()` or `menu()` prompt it interrupts the code that asked, as in plain R. `Ctrl+D` on an empty line quits.
- `options(width)` follows the terminal width as you resize it, unless you set `width` yourself.
- On macOS and Linux, closing the terminal ends the console, whatever R is doing, as it ends plain R. If you started it from bash or zsh, you can let a long calculation finish: press `Ctrl+Z`, then type `bg` and `disown` before you close the terminal. The console ends once the calculation is done.

### Completion

Press Tab to complete. A single match is inserted directly; otherwise a menu opens. Keep typing to narrow it, use Tab/Shift+Tab or the arrow keys to move, Enter to accept, and Esc to close. If nothing matches, Tab does nothing. On a blank line, or before any code on the line, Tab indents by two spaces.

Completion uses R's own completion engine on your live session. It covers objects and functions, `df$` columns, `obj@` slots, function arguments (`name = `), `pkg::` exports, and file paths inside strings. After `library(`, `require(`, `requireNamespace(` or `loadNamespace(`, it completes installed package names. If a completion is slow, `Ctrl+C` interrupts it, as it would interrupt any R code; compiled code that never checks for interrupts can't be stopped this way.

### Colored output

The console colors output with your terminal theme's own palette, so it suits light and dark themes without configuration. `raven.console.colorOutput` chooses how much:

| Value | Effect |
|-------|--------|
| `streams` (default) | Errors in red, warnings in yellow, and other messages in cyan. Ordinary output is unchanged. |
| `values` | Also colors quoted strings and `NA`/`NULL`/`TRUE`/`FALSE`/`Inf` in printed values. Numbers and `[1]`-style indices keep your terminal's text color. |
| `off` | No colors added. |

Output that already has colors, such as from the cli package or crayon, always keeps them. R gives the console text, not condition objects, so the colors come from recognising R's own error and warning headers (in your session's language). The rare message that happens to start like an R warning is colored as one.

Raven's console replaces the [colorout](https://github.com/jalvesaq/colorout) package. If your `.Rprofile` loads colorout, the console turns it off for that session and says so in one dimmed line, because colorout writes to the terminal directly and would bypass the console's handling of output. Set `raven.console.colorOutput` to `values` to color strings and constants in printed values, as colorout does.

### Running code from the editor

Code you send from the editor (Run Line or Selection, Run Chunk, Source File, and so on) goes straight to Raven's console instead of being typed into the terminal, so blocks of any size start immediately. The console shows each line at its prompt with highlighting, as if you'd typed it, with output in between. If a line fails with an error, the rest of that block doesn't run, so you get one error instead of a cascade. Anything you were typing at the console prompt is set aside and comes back afterwards.

### Debugging

Raven's console includes a debugger for VS Code: breakpoints, stepping, the call stack, variables and the Debug Console, attached automatically when R stops. An uncaught error in code from a file also prints a [traceback](debugger.md#tracebacks) with clickable file locations that you can [open in the debugger](debugger.md#inspect-the-last-error) afterwards, and warnings from your files say [where they came from](debugger.md#where-warnings-came-from). See [Debugger](debugger.md).

### Outside VS Code

The console is the `raven console` command of the `raven` binary (see [CLI](cli.md#raven-console)), so you can run it in any terminal. R's own options pass through, for example `raven console --no-save --vanilla`.

## Keyboard shortcuts

| Mac | Windows/Linux | Action |
|-----|---------------|--------|
| `Cmd+Enter` | `Ctrl+Enter` | Run line or selection (every supported file type) |
| `Shift+Cmd+Enter` | `Shift+Ctrl+Enter` | Source File (`.R`), Knit Preview (`.Rmd` / `.Rmarkdown`), or Quarto Preview (`.qmd`); all require Raven's R console to be active |

You can also run these commands from the editor toolbar menu (the `▶` button) or the Command Palette (`Cmd+Shift+P`). Chunk shortcuts are listed in [Code chunks](chunks.md#keyboard-shortcuts) and compared with other tools in [Keybindings](keybinding-comparison.md).

## Commands

| Command | Description |
|---------|-------------|
| Run Line or Selection | Sends the current selection to R. With no selection, detects and sends the complete multi-line statement at the cursor. |
| Run Upward Lines | Sends all lines from the start of the file to the current line, extending to complete any multi-line statement. |
| Run Downward Lines | Sends all lines from the current line to the end of the file, extending upward to include the full statement start. |
| Source File | Runs `source("filepath", echo = TRUE)` in the R console. |
| Choose R Console | Opens a menu of consoles to send code to; see [Choose a console](#choosing-the-r-program). |
| Use Raven's Keyboard Shortcuts Instead of vscode-R's | Adds user keybindings so `Cmd+Enter` and Raven's other shortcuts run Raven's commands when vscode-R is installed; see [Cmd+Enter next to vscode-R](coexistence.md#cmdenter-next-to-vscode-r). |

### Quick inspection commands

These commands wrap the word under the cursor (or the current selection) in a common inspection function and send it to the R console, so one keystroke checks an object's shape. They're in the Raven category, so typing `Raven:` in the Command Palette lists them all. They have no default keybindings; bind them in `keybindings.json` if you want shortcuts.

| Command | Sends to R |
|---------|------------|
| Raven: Show nrow | `nrow(<target>)` |
| Raven: Show length | `length(<target>)` |
| Raven: Show head | `head(<target>)` |
| Raven: Show head (transposed) | `t(head(<target>))` |
| Raven: Show names | `names(<target>)` |
| Raven: View | `View(<target>)` |

If a selection is active, the whole selection is the target, which suits expressions like `df$col` or `subset(df, x > 0)`. Otherwise the word at the cursor is the target. The commands run when the active editor's language is `r`, `rmd`, or `quarto`. In a `.Rmd`, `.Rmarkdown`, or `.qmd` file, put the cursor on an R identifier inside an R chunk; on a prose word, the command sends something R will reject.

A single-line wrapped expression is always pasted directly into the terminal. If the wrapped expression spans several lines (because the selection did), it follows your `raven.sendToR.sendMethod` setting. This keeps a one-liner like `nrow(x)` out of a temp file even when you set `tempfile` mode for normal sends.

## Editor toolbar

A `▶` button in the editor title bar for `.R`, `.Rmd`, `.Rmarkdown`, and `.qmd` files opens a menu of send commands for that file type. The main entries send code to the R console, opening one if none is open. **Choose R Console** at the bottom of the menu changes which console that is. The Terminal submenu sends the same code to whichever terminal is active in VS Code, such as R running inside `tmux`, a Docker container, or any other terminal session.

| File type | Main entries | Terminal submenu |
|---|---|---|
| `.R` | Run Line or Selection, Run Upward Lines, Run Downward Lines, Source File | The same four entries |
| `.Rmd`, `.Rmarkdown`, `.qmd` | Run Line or Selection, Run Current Chunk, Run Current Chunk and Move, Run Above Chunks, Run Below Chunks, Run All Chunks; Knit Preview and Knit: Export to HTML / PDF / Word for R Markdown when Raven's R console is active | The same chunk entries, without the knit commands |

In documents, the entries that would include prose or YAML (Run Upward Lines, Run Downward Lines, Source File) are hidden. The Terminal submenu has no knit commands because knitr always renders the document on disk rather than in the active terminal. In `.R` files with `# %%` cells, the chunk commands are in the CodeLens and the Command Palette, not the toolbar.

`Shift+Cmd+Enter` (`Shift+Ctrl+Enter`) runs Knit Preview on `.Rmd` / `.Rmarkdown` files when knit is enabled, and Quarto Preview on `.qmd` files. Quarto Preview and Render require Raven's R console to be active and a trusted workspace. When the console is off, the Preview shortcut is unbound, but Stop Quarto Preview stays in the Command Palette so you can still stop a running preview.

Code sent through the Terminal submenu follows the same [send method](#send-method) as the main commands. Terminal: Source File runs `source()` on the document's saved path, saving first if the buffer has unsaved changes.

> [!TIP]
> For an R session that survives disconnecting from a remote host (closing your laptop, losing internet), start `tmux` on the remote host, run R inside it, and send code with the Terminal submenu. tmux keeps running independently of your VS Code connection, so you can reconnect hours or days later with the session and any long-running computation (MCMC sampling in Stan or JAGS, large simulations) still intact.

The Terminal submenu commands have no default keybindings: `raven.terminal.runLineOrSelection`, `raven.terminal.runUpwardLines`, `raven.terminal.runDownwardLines`, `raven.terminal.sourceFile`, `raven.terminal.runCurrentChunk`, `raven.terminal.runCurrentChunkAndMove`, `raven.terminal.runAboveChunks`, `raven.terminal.runBelowChunks`, and `raven.terminal.runAllChunks`. Assign your own in `keybindings.json`. A common convention mirrors the main shortcuts with `Option` (Mac) or `Alt` (Windows/Linux) in place of `Cmd`/`Ctrl`, for example binding `alt+enter` to `raven.terminal.runLineOrSelection`.

## Statement detection

With no text selected, Run Line or Selection detects complete R statements that span several lines. It recognizes:

- Unmatched brackets: `(`, `[`, `{` that haven't been closed.
- Trailing operators: lines ending with `+`, `-`, `*`, `/`, `^`, `|>`, `%>%`, `%any%`, `||`, `&&`, `|`, `&`, `~`, `=`, `<-`, `->`, `<<-`, `->>`, `<=`, `>=`, `==`, `!=`, `<`, `>`, `,`, `::`, `:::`.
- Continuation lines: lines starting with `|>`, `%>%`, `)`, `]`, `}`, `+`, or other operators.

So pipe chains, multi-line function calls, ggplot layers, and if/else blocks are sent as complete units:

```r
# Cursor anywhere in this block sends all 3 lines:
df |>
  filter(x > 1) |>
  select(a, b)

# Same for ggplot:
ggplot(df, aes(x, y)) +
  geom_point() +
  theme_minimal()

# And function calls:
result <- foo(
  x = 1,
  y = 2
)
```

## Cursor advancement

By default, the cursor moves to the next line after you send a single statement (not a selection or file), so repeated `Cmd+Enter` presses run code line by line. Turn this off with `raven.sendToR.advanceCursorOnSend`.

## Send method

This section applies to plain R, arf, and radian, and to the Terminal submenu. Raven's console [receives code directly](#running-code-from-the-editor) instead, and vscode-R uses [its own setting](#send-to-vscode-r).

By default (`auto`), Raven pastes short blocks directly and switches to a temporary file once a block has at least `raven.sendToR.autoTempFileThresholdLines` lines, running it with `source()`. The default threshold is 25, so blocks of up to 24 lines are pasted and blocks of 25 or more go through a temp file. Override this with `raven.sendToR.sendMethod`:

- `paste` always pastes. For multi-line code, it uses bracketed paste mode to deliver the block as a single unit.
- `tempfile` always writes to a temp file and runs `source()`. Use this when you want larger and smaller sends to follow the same `source()` path.

### Why `auto` switches to a temp file for larger blocks

Pasting works well for short blocks. For longer blocks it gets slow: the terminal feeds characters to R's stdin one at a time, so code that would start sooner through `source()` can take noticeably longer to type out. Writing larger blocks to a temp file and sourcing them avoids the inter-line paste delay and bracketed-paste compatibility issues.

The default threshold of 25 lines is arbitrary but reasonable: most blocks below it paste fast and reliably on a local terminal. Lower it for slow remote connections; raise it if you prefer to see your code echoed in the terminal. If you want raw paste output everywhere rather than `source()` echoing, set `raven.sendToR.sendMethod` to `"paste"`. For how the [REditorSupport extension](https://marketplace.visualstudio.com/items?itemName=REditorSupport.r) sends code, see [Comparison: R console](comparison.md#r-console).

<a id="configuration-options"></a>

## Settings

| Setting | Default | Effect |
|---------|---------|--------|
| `raven.rConsole.activation` | `"auto"` | Whether Raven's R console activates; see [Coexistence](coexistence.md#the-ravenrconsoleactivation-setting) |
| `raven.rTerminal.program` | `"ask"` | Which console to open when you send code and none is open: `"ask"`, `"auto"`, `"arf"`, `"vscode-R"`, `"raven"`, `"R"`, or `"radian"` |
| `raven.console.editMode` | `"emacs"` | Key bindings in Raven's console: `"emacs"` or `"vi"`; see [Console key bindings](console-key-bindings.md) |
| `raven.console.colorOutput` | `"streams"` | Output colors in Raven's console: `"streams"`, `"values"`, or `"off"` |
| `raven.sendToR.advanceCursorOnSend` | `true` | Move the cursor to the next line after sending a single statement |
| `raven.sendToR.sendMethod` | `"auto"` | How code is sent to consoles other than Raven's: `"auto"`, `"paste"`, or `"tempfile"` |
| `raven.sendToR.autoTempFileThresholdLines` | `25` | In `auto` mode, blocks with at least this many lines use a temp file; smaller blocks are pasted |

All settings, with types and allowed values, are in the [settings reference](settings-reference.md).

## See also

- [Debugger](debugger.md)
- [Code chunks](chunks.md)
- [Plot viewer](plot-viewer.md) and [Data viewer](data-viewer.md)
- [Coexistence with other R extensions](coexistence.md)
- [Command line: `raven console`](cli.md#raven-console)

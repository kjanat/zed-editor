---
title: Language Server and Tree-sitter Config - Zed
description: Configure language support in Zed with Tree-sitter for syntax highlighting and LSP for diagnostics, completion, and formatting.
---

# Configuring Supported Languages

Zed's language support is built on two technologies:

1. **Tree-sitter** handles syntax highlighting and structure-based features like
   the outline panel.
2. **Language Server Protocol (LSP)** provides semantic features: code
   completion, diagnostics, go-to-definition, and refactoring.

This page covers language-specific settings, file associations, language server
configuration, formatting, linting, and syntax highlighting.

See [Supported Languages](./languages.md) for the list of available languages.
You can [define a language locally](#add-a-language-without-an-extension)
or [build an extension](./extensions/languages.md) to distribute it.

## Language-specific Settings

Open the **Settings Editor** ({#kb zed::OpenSettings}), select **Languages & Tools**,
and choose a language. Change the settings you want to override for that language.

Or edit the `languages` key in `settings.json`. This example changes indentation
and formatting for Python and JavaScript.

```json [settings]
{
  "languages": {
    "Python": {
      "tab_size": 4,
      "formatter": "language_server",
      "format_on_save": "on"
    },
    "JavaScript": {
      "tab_size": 2,
      "formatter": {
        "external": {
          "command": "prettier",
          "arguments": ["--stdin-filepath", "{buffer_path}"]
        }
      }
    }
  }
}
```

You can customize a wide range of settings for each language, including:

- [`tab_size`](./reference/all-settings.md#tab-size): The number of spaces for
  each indentation level
- [`formatter`](./reference/all-settings.md#formatter): The tool used for code
  formatting
- [`format_on_save`](./reference/all-settings.md#format-on-save): Whether to
  automatically format code when saving
- [`enable_language_server`](./reference/all-settings.md#enable-language-server):
  Toggle language server support
- [`hard_tabs`](./reference/all-settings.md#hard-tabs): Use tabs instead of
  spaces for indentation
- [`preferred_line_length`](./reference/all-settings.md#preferred-line-length):
  The recommended maximum line length
- [`soft_wrap`](./reference/all-settings.md#soft-wrap): How to wrap long lines
  of code
- [`show_completions_on_input`](./reference/all-settings.md#show-completions-on-input):
  Whether or not to show completions as you type
- [`show_completion_documentation`](./reference/all-settings.md#show-completion-documentation):
  Whether to display inline and alongside documentation for items in the
  completions menu
- [`colorize_brackets`](./reference/all-settings.md#colorize-brackets): Whether
  to use tree-sitter bracket queries to detect and colorize the brackets in the
  editor (also known as "rainbow brackets")

These settings allow you to maintain specific coding styles across different
languages and projects.

## File Associations

Zed automatically detects file types based on their extensions, but you can
customize these associations to fit your workflow.

To set up custom file associations, use the
[`file_types`](./reference/all-settings.md#file-types) setting in your
`settings.json`:

```json [settings]
"file_types": {
  "C++": ["c"],
  "TOML": ["MyLockFile"],
  "Dockerfile": ["Dockerfile*"]
}
```

This configuration tells Zed to:

- Treat `.c` files as C++ instead of C
- Recognize files named "MyLockFile" as TOML
- Apply Dockerfile syntax to any file starting with "Dockerfile"

You can use glob patterns for more flexible matching, allowing you to handle
complex naming conventions in your projects.

## Add a Language Without an Extension

Create a folder for each language under `languages` next to your **user**
`settings.json`. On Windows the default folder is `%APPDATA%\Zed\languages`.
On macOS and Linux it is usually `~/.config/zed/languages`. Zed watches this
folder and updates open files when you edit the configuration, parser, or
queries. If an edit is invalid, Zed keeps the last working definition.
Delete the folder for a language or its `config.toml` to unregister it.
Zed ignores language definitions in project directories.

For example, to treat `.rec` files as a language called Records, create
`languages/records/config.toml` with the following contents.

```toml
name          = "Records"
path_suffixes = ["rec"]
grammar       = "json"
```

Choose a unique language name. You can use the same
[language metadata](./extensions/languages.md#language-metadata) as an extension,
including `first_line_pattern`, `line_comments`, and `brackets`. Omit `grammar`
if you only need file detection and a language server.

### Use a Tree-sitter Grammar

The example uses Zed's built-in JSON parser. To supply your own parser, put
a Tree-sitter WebAssembly file named `<grammar>.wasm` beside `config.toml`.
For example, for a parser exporting `tree_sitter_records`, set
`grammar = "records"` and save the file as `records.wasm`. The local parser
takes precedence for this language only. You supply the compiled parser and
update it yourself.

Create `languages/records/highlights.scm` with queries for your grammar's node
names. For the JSON example, use the following patterns.

```scheme
(string) @string
(number) @number
```

Open a file named `sample.rec` containing `["score", 42]`.
The status bar should show Records, and the theme should color the string
and number. You can add other [Tree-sitter queries](./extensions/languages.md#tree-sitter-queries)
such as `indents.scm`, `outline.scm`, and `injections.scm` in the same folder.

To [run a local language server](#run-a-language-server-without-an-extension),
open the **Settings Editor** ({#kb zed::OpenSettings}) and select
**Languages & Tools → Records**. Under **LSP**, turn on **Enable Language Server**.
Next to **Language Servers**, choose **Edit in settings.json** to set the
server name and command.

Or open `settings.json` directly and use the language name from `config.toml`.
If you have `records-lsp` on your `PATH`, add these settings.

```json [settings]
{
  "languages": {
    "Records": { "language_servers": ["records-lsp"] }
  },
  "lsp": {
    "records-lsp": { "binary": { "path": "records-lsp" } }
  }
}
```

For SSH projects, also place `config.toml` in the remote user's Zed language
folder and install the server on the remote machine. Keep the parser and
queries on the machine running the editor.

## Working with Language Servers

Language servers are a crucial part of Zed's intelligent coding features,
providing capabilities like auto-completion, go-to-definition, and real-time
error checking.

### What are Language Servers?

Language servers implement the Language Server Protocol (LSP), which
standardizes communication between the editor and language-specific tools. This
allows Zed to support advanced features for multiple programming languages
without implementing each feature separately.

Some key features provided by language servers include:

- Code completion
- Error checking and diagnostics
- Code navigation (go to definition, find references)
- Code actions (Rename, extract method)
- Hover information
- Workspace symbol search

### Managing Language Servers

Zed simplifies language server management for users:

1. Automatic Download: When you open a file with a matching file type, Zed
   automatically downloads the appropriate language server. Zed may prompt you
   to install an extension for known file types.

2. Storage Location:

   - macOS: `~/Library/Application Support/Zed/languages`
   - Linux: `$XDG_DATA_HOME/zed/languages`,
     `$FLATPAK_XDG_DATA_HOME/zed/languages`, or
     `$HOME/.local/share/zed/languages`

3. Automatic Updates: Zed keeps your language servers up-to-date, ensuring you
   always have the latest features and improvements.

### Choosing Language Servers

Some languages in Zed offer multiple language server options. You might have
multiple extensions installed that bundle language servers targeting the same
language, potentially leading to overlapping capabilities. To ensure you get the
functionality you prefer, Zed allows you to prioritize which language servers
are used and in what order.

You can specify your preference using the `language_servers` setting:

```json [settings]
"languages": {
  "PHP": {
    "language_servers": ["intelephense", "!phpactor", "!phptools", "!phpantom", "..."]
  }
}
```

In this example:

- `intelephense` is set as the primary language server.
- `phpactor`, `phptools` and `phpantom` are disabled (note the `!` prefix).
- `"..."` expands to the rest of the language servers registered for PHP that
  are not already listed.

The `"..."` entry acts as a wildcard that includes any registered language
server you haven't explicitly mentioned. Servers you list by name keep their
position, and `"..."` fills in the remaining ones at that point in the list.
Servers prefixed with `!` are excluded entirely. This means that if a new
language server extension is installed or a new server is registered for a
language, `"..."` will automatically include it. If you want full control over
which servers are enabled, omit `"..."` — only the servers you list by name will
be used.

Some language servers are disabled by default for some of their languages, e.g.
`typescript-language-server` for TypeScript, or `ty` for Python. Extensions can
also mark their language servers as
[disabled by default](./extensions/languages.md#opt-in-language-servers). Such
servers are never included by `"..."`, regardless of your configuration, and
only start when you list them by name, e.g. `["my-alternative-server", "..."]`.

#### Examples

Suppose you're working with Ruby. The default configuration is:

```json [settings]
{
  "languages": {
    "Ruby": {
      "language_servers": [
        "solargraph",
        "!ruby-lsp",
        "!rubocop",
        "!sorbet",
        "!steep",
        "!kanayago",
        "!fuzzy-ruby-server",
        "..."
      ]
    }
  }
}
```

When you override `language_servers` in your settings, your list **replaces**
the default entirely. This means default-disabled servers like `kanayago` will
be re-enabled by `"..."` unless you explicitly disable them again.

| Configuration                                     | Result                                                                                  |
| ------------------------------------------------- | --------------------------------------------------------------------------------------- |
| `["..."]`                                         | `solargraph`, `ruby-lsp`, `rubocop`, `sorbet`, `steep`, `kanayago`, `fuzzy-ruby-server` |
| `["ruby-lsp", "..."]`                             | `ruby-lsp`, `solargraph`, `rubocop`, `sorbet`, `steep`, `kanayago`, `fuzzy-ruby-server` |
| `["ruby-lsp", "!solargraph", "!kanayago", "..."]` | `ruby-lsp`, `rubocop`, `sorbet`, `steep`, `fuzzy-ruby-server`                           |
| `["ruby-lsp", "solargraph"]`                      | `ruby-lsp`, `solargraph`                                                                |

> Note: In the first example, `"..."` includes `kanayago` even though it is
> disabled by default. The override replaced the default list, so the
> `"!kanayago"` entry is no longer present. To keep it disabled, you must
> include `"!kanayago"` in your configuration.

#### Top-level language settings

Every language setting can also be set at the top level of `settings.json`,
outside the `languages` map. Top-level entries are the default for all
languages: a language-specific value always **replaces** the top-level one
entirely, the two are never merged.

### Run a Language Server Without an Extension

Install a language server that communicates over standard input and output
(stdio). In the **Settings Editor** ({#kb zed::OpenSettings}), go to
**Languages & Tools** and choose your language. Under **LSP**, turn on
**Enable Language Server**. Next to **Language Servers**, choose
**Edit in settings.json**. The custom command requires JSON.

Or open your user settings file or `.zed/settings.json` directly. Choose a name
for the server, set its `binary.path`, and list that name under each language
that should use it. This example uses a locally installed `marksman` for Markdown.

```json [settings]
{
  "lsp": {
    "local-marksman": {
      "binary": {
        "path": "marksman",
        "arguments": ["server"]
      }
    }
  },
  "languages": {
    "Markdown": {
      "language_servers": ["local-marksman", "..."]
    }
  }
}
```

Use an absolute path, a project-relative path, or a command on your `PATH`.
Zed waits for workspace trust before starting the server. You manage its
installation and updates.

The `"..."` keeps the other Markdown servers enabled. A custom server only
starts when you list it by name. If a built-in or extension adapter already
handles that name for the language, Zed uses that adapter with your binary
override.

You can also set `binary.env`, `initialization_options`, and `settings` as
described under [Configuring Language Servers](#configuring-language-servers).
For a new language, [add a local definition](#add-a-language-without-an-extension)
to configure file detection and syntax highlighting.

### Toolchains

Some language servers need to be configured with a current "toolchain", which is
an installation of a specific version of a programming language compiler or/and
interpreter, which can possibly include a full set of dependencies of a project.
An example of what Zed considers a toolchain is a virtual environment in Python.
Not all languages in Zed support toolchain discovery and selection, but for
those that do, you can specify the toolchain from a toolchain picker (via
{#action toolchain::Select}). To learn more about toolchains in Zed, see
[`toolchains`](./toolchains.md).

### Configuring Language Servers

When configuring language servers in your `settings.json`, autocomplete
suggestions include all available LSP adapters recognized by Zed, not only those
currently active for loaded languages. This helps you discover and configure
language servers before opening files that use them.

Many language servers accept custom configuration options. You can set these in
the `lsp` section of your `settings.json`:

```json [settings]
"lsp": {
  "rust-analyzer": {
    "initialization_options": {
      "check": {
        "command": "clippy"
      }
    }
  }
}
```

This example configures the Rust Analyzer to use Clippy for additional linting
when saving files.

#### Nested objects

When configuring language server options in Zed, it's important to use nested
objects rather than dot-delimited strings. This is particularly relevant when
working with more complex configurations. Let's look at a real-world example
using the TypeScript language server:

Suppose you want to configure the following settings for TypeScript:

- Enable strict null checks
- Set the target ECMAScript version to ES2020

Here's how you would structure these settings in Zed's `settings.json`:

```json [settings]
"lsp": {
  "typescript-language-server": {
    "initialization_options": {
      // These are not supported (VSCode dotted style):
      // "preferences.strictNullChecks": true,
      // "preferences.target": "ES2020"
      //
      // These is correct (nested notation):
      "preferences": {
        "strictNullChecks": true,
        "target": "ES2020"
      },
    }
  }
}
```

#### Possible configuration options

Language servers may use different configuration options depending on the
implementation.

- [initializationOptions](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#version_3_17_0)

Sent once during language server startup, requires server's restart to reapply
changes.

For example, rust-analyzer and clangd rely on this way of configuring only.

```json [settings]
"lsp": {
  "rust-analyzer": {
    "initialization_options": {
      "checkOnSave": false
    }
  }
}
```

- [Configuration Request](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#workspace_configuration)

May be queried by the server multiple times. Most of the servers would rely on
this way of configuring only.

```json [settings]
"lsp": {
  "tailwindcss-language-server": {
    "settings": {
      "tailwindCSS": {
        "emmetCompletions": true,
      },
    }
  }
}
```

Apart from the LSP-related server configuration options, certain servers in Zed
allow configuring the way binary is launched by Zed.

Language servers are automatically downloaded or launched if found in your path,
if you wish to specify an explicit alternate binary you can specify that in
settings:

```json [settings]
"lsp": {
  "rust-analyzer": {
    "binary": {
      // Whether to fetch the binary from the internet, or attempt to find locally.
      "ignore_system_version": false,
      "path": "/path/to/langserver/bin",
      "arguments": ["--option", "value"],
      "env": {
        "FOO": "BAR"
      }
    }
  }
}
```

Environment variables for every language server go in `global_lsp_settings`.
A key in a server's `binary.env` overrides the same key there:

```json [settings]
{
  "global_lsp_settings": {
    "env": {
      "MISE_AUTO_INSTALL": "false"
    }
  }
}
```

### Enabling or Disabling Language Servers

You can toggle language server support globally or per-language:

```json [settings]
"languages": {
  "Markdown": {
    "enable_language_server": false
  }
}
```

This disables the language server for Markdown files, which can be useful for
performance in large documentation projects. You can configure this globally in
your `~/.config/zed/settings.json` or inside a `.zed/settings.json` in your
project directory.

## Formatting and Linting

Zed provides support for code formatting and linting to maintain consistent code
style and catch potential issues early.

### Configuring Formatters

Zed supports both built-in and external formatters. See
[`formatter`](./reference/all-settings.md#formatter) docs for more. You can
configure formatters globally or per-language in your `settings.json`:

```json [settings]
"languages": {
  "JavaScript": {
    "formatter": {
      "external": {
        "command": "prettier",
        "arguments": ["--stdin-filepath", "{buffer_path}"]
      }
    },
    "format_on_save": "on"
  },
  "Rust": {
    "formatter": "language_server",
    "format_on_save": "on"
  }
}
```

This example uses Prettier for JavaScript and the language server's formatter
for [Rust](./languages/rust.md), both set to format on save.

To disable formatting for a specific language:

```json [settings]
"languages": {
  "Markdown": {
    "format_on_save": "off"
  }
}
```

### Setting Up Linters

Linting in Zed is typically handled by language servers. Many language servers
allow you to configure linting rules:

```json [settings]
"lsp": {
  "eslint": {
    "settings": {
      "codeActionOnSave": {
        "rules": ["import/order"]
      }
    }
  }
}
```

This configuration sets up ESLint to organize imports on save for
[JavaScript](./languages/javascript.md) files.

To run linter fixes automatically on save:

```json [settings]
"languages": {
  "JavaScript": {
    "formatter": {
      "code_action": "source.fixAll.eslint"
    }
  }
}
```

### Formatting Selections

Zed supports formatting only the selected text via {#action
editor::FormatSelections} ({#kb editor::FormatSelections}). How this works
depends on the configured formatter:

- The action is only shown when the active formatter can actually format ranges
  for at least one selected buffer.
- **Language server**: Sends an LSP range formatting request for each selection.
  This provides the most precise selection-only formatting, and is only
  available when the configured language server advertises range-formatting
  support.
- **Prettier**: Uses Prettier's built-in range formatting to format the
  encompassing range of all selections. Any resulting edits that fall outside
  the selected ranges are discarded, so only the selected code is modified.
- **External commands**: External command formatters do not support range
  formatting and are skipped when formatting selections.
- **Code action formatters**: Code actions operate on the whole buffer, so they
  do not enable `format selections` on their own.

### Integrating Formatting and Linting

Zed allows you to run both formatting and linting on save. Here's an example
that uses Prettier for formatting and ESLint for linting JavaScript files:

```json [settings]
"languages": {
  "JavaScript": {
    "formatter": [
      {
        "code_action": "source.fixAll.eslint"
      },
      {
        "external": {
          "command": "prettier",
          "arguments": ["--stdin-filepath", "{buffer_path}"]
        }
      }
    ],
    "format_on_save": "on"
  }
}
```

### Troubleshooting

If you encounter issues with formatting or linting:

1. Check Zed's log file for error messages (Use the command palette: {#action
   zed::OpenLog})
2. Ensure external tools (formatters, linters) are correctly installed and in
   your PATH
3. Verify configurations in both Zed settings and language-specific config files
   (e.g., `.eslintrc`, `.prettierrc`)

## Syntax Highlighting and Themes

Zed offers customization options for syntax highlighting and themes, allowing
you to tailor the visual appearance of your code.

### Customizing Syntax Highlighting

Zed uses Tree-sitter grammars for syntax highlighting. Override the default
highlighting using the `theme_overrides` setting.

This example makes comments italic and changes the color of strings:

```json [settings]
"theme_overrides": {
  "One Dark": {
    "syntax": {
      "comment": {
        "font_style": "italic"
      },
      "string": {
        "color": "#00AA00"
      }
    }
  }
}
```

### Selecting and Customizing Themes

Change your theme:

1. Use the theme selector ({#kb theme_selector::Toggle})
2. Or set it in your `settings.json`:

```json [settings]
"theme": {
  "mode": "dark",
  "dark": "One Dark",
  "light": "GitHub Light"
}
```

Create custom themes by creating a JSON file in `~/.config/zed/themes/`. Zed
will automatically detect and make available any themes in this directory.

### Using Theme Extensions

Zed supports theme extensions. Browse and install theme extensions from the
Extensions panel ({#kb zed::Extensions}).

To create your own theme extension, refer to the
[Developing Theme Extensions](./extensions/themes.md) guide.

## Using Language Server Features

### Semantic Tokens

Semantic tokens provide richer syntax highlighting by using type and scope
information from language servers. Enable them with the `semantic_tokens`
setting:

```json [settings]
"semantic_tokens": "combined"
```

- `"off"` — Tree-sitter highlighting only (default)
- `"combined"` — LSP semantic tokens overlaid on tree-sitter
- `"full"` — LSP semantic tokens replace tree-sitter entirely

You can customize token colors and styles through
`global_lsp_settings.semantic_token_rules` in your settings.

→ [Semantic Tokens documentation](./semantic-tokens.md)

### Inlay Hints

Inlay hints provide additional information inline in your code, such as
parameter names or inferred types. Configure inlay hints in your
`settings.json`:

```json [settings]
"inlay_hints": {
  "enabled": true,
  "show_type_hints": true,
  "show_parameter_hints": true,
  "show_other_hints": true
}
```

Hover a hint to see its tooltip, and double-click it to insert it into the code,
if the language server provides the edits for that (for example, rust-analyzer's
type hints). If a hint has a command, clicking it runs that command instead.

{#action editor::AcceptInlayHint} inserts the first editable hint within the
selection, one hint per invocation.

For language-specific inlay hint settings, refer to the documentation for each
language.

### Code Actions

Code actions provide quick fixes and refactoring options. Access code actions
using the {#action editor::ToggleCodeActions} command or by clicking the
lightbulb icon that appears next to your cursor when actions are available.

### Go To Definition and References

Use these commands to navigate your codebase:

- {#action editor::GoToDefinition} (<kbd>f12|f12</kbd>)
- {#action editor::GoToTypeDefinition} (<kbd>cmd-f12|ctrl-f12</kbd>)
- {#action editor::FindAllReferences} (<kbd>shift-f12|shift-f12</kbd>)

### Rename Symbol

To rename a symbol across your project:

1. Place your cursor on the symbol
2. Use the {#action editor::Rename} command (<kbd>f2|f2</kbd>)
3. Enter the new name and press Enter

These features depend on the capabilities of the language server for each
language.

When renaming a symbol that spans multiple files, Zed will open a preview in a
multibuffer. This allows you to review all the changes across your project
before applying them. To confirm the rename, simply save the multibuffer. If you
decide not to proceed with the rename, you can undo the changes or close the
multibuffer without saving.

### Hover Information

Use the {#action editor::Hover} command to display information about the symbol
under the cursor. This often includes type information, documentation, and links
to relevant resources.

### Workspace Symbol Search

The {#action project_symbols::Toggle} command allows you to search for symbols
(functions, classes, variables) across your entire project. This is useful for
quickly navigating large codebases.

### Code Completion

Zed provides intelligent code completion suggestions as you type. You can
manually trigger completion with the {#action editor::ShowCompletions} command.
Use <kbd>tab|tab</kbd> or <kbd>enter|enter</kbd> to accept suggestions.

### Diagnostics

Language servers provide real-time diagnostics (errors, warnings, hints) as you
code. View all diagnostics for your project using the {#action
diagnostics::Deploy} command.

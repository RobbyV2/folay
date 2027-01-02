# folay

folay (folder/file overlay) places files from other sources into a project, hides them from the project's git, and sends your edits back to where they belong. A source is a git repository, a plain folder, or a command provider, and a project can use several at once, one above the other.

## Install

- **Linux / macOS:** `curl -fsSL https://github.com/RobbyV2/folay/releases/latest/download/install.sh | sh`
- **Windows (PowerShell):** `irm https://github.com/RobbyV2/folay/releases/latest/download/install.ps1 | iex` (or run the `-setup.exe` installer from Releases)
- **Homebrew:** `brew tap-new local/folay && curl -fsSL https://github.com/RobbyV2/folay/releases/latest/download/folay.rb -o "$(brew --repository local/folay)/Formula/folay.rb" && brew install local/folay/folay`
- **Debian / Ubuntu:** download the `.deb` from Releases and run `sudo apt install ./folay_*_amd64.deb`
- **Arch Linux:** download the `.pkg.tar.zst` from Releases and run `sudo pacman -U ./folay-bin-*.pkg.tar.zst`, or build from the release `PKGBUILD`
- **From source:** `cargo install --path .`

## Usage

```sh
cd some-project
folay clone git@host:me/overlays.git --dir "{{ owner }}/{{ project }}"
folay add NOTES.md notes               # make files and folders part of the overlay
folay add --from dvc data/model.bin    # track large files via a provider (dvc built in)
folay push                             # send edits to their layers and providers
folay pull                             # on every machine

folay clone git@company:overlays/some-project.git    # goes beneath yours
folay config 'paths."docs/"' '["some-project"]'      # its docs only, and edits go back to it
folay env --as sh                                    # print resolved [env] without writing to disk
folay get .env                                       # print a file or template without placing it
folay sync                                           # pull and push once without prompts
folay status
```

## Sync across devices

Set the triggers once in your layer. Replace `overlays` with its name from `folay status`.

```sh
folay config layer.overlays.pull '["change"]'
folay config layer.overlays.push '["change"]'
folay push overlays
```

On each device, clone the same layer, review its settings with `folay accept` and run `folay service install .` in the project. One user service watches all registered projects. For a foreground session, run `folay watch .`.

The watcher sends edits after a short pause and checks the remote about once a minute. For a different pace on one device, use `folay config --to local layer.overlays.pull '["15m"]'`. Run `folay sync` for an immediate round. Use `folay rm` to send deletions.

Folay merges independent edits. When edits overlap, `folay status` names the file. Run `folay pull`, resolve the marked lines and run `folay push`.

## Paths across devices

Use `folay clone --relative ../shared` to move a project and its sibling layer together. Folay resolves the argument from your current directory and saves the path relative to the project root. This also works for local `--remote name=path` values. URLs and templates keep their spelling.

For different layouts, put one rule in the shared layer and choose the local value on each machine. For example, run `folay config --to local env.EDITOR_DIR ~/tools/editor` on one machine and use a different directory on the other.

```toml
[paths]
"snippets/" = { place = "directory" }

[links]
"theme.json" = ["{{ env.EDITOR_DIR }}/theme.json", "preview/{{ path }}"]
snippets = "{{ config_dir }}/editor/snippets"
"keys.conf" = "{{ '~/keyboard.conf' if os == 'linux' else '' }}"
```

Each link gives a managed file or directory another name. An empty result skips that destination. Relative names start at the project root, even from a subdirectory. Use `~/` for home or an absolute path for another location. Edits through a link sync under the original name. Prefer a directory link for editors that replace files on save. Replacing an individual symlink disconnects that name, and Folay leaves the replacement alone.

Review destinations before accepting settings, especially paths outside the project. Use `folay --dry-run pull` to preview and `folay status -v` to inspect them. Folay requires OS symlink support, leaves existing files alone and hides links in the project from Git. Change a destination with `folay config --to local 'links."theme.json"' other/theme.json` or set it to `'[]'` to disable the links here. Removing a rule withdraws matching links.

Templates can use `hostname` (this machine), `os`, `arch`, `home`, `config_dir`, `data_dir`, `cache_dir` and, where available, `state_dir` and `runtime_dir`. The user setting `projects = ["{{ home }}/work/{{ env.TEAM }}/*"]` can use these values before discovery. Within a project, `root` is its absolute path, `folder` is its actual directory name, and `project`, `owner` and `host` can describe the Git origin. For instance, a source of `"{{ root }}/../{{ folder }}-assets"` follows the local name of a checkout.

## Several remotes

A layer can have more than one remote. Folay keeps them equal, and any one of them is enough to go on.

```sh
folay config layer.overlays.remotes.backup.from https://other.example/me/overlays.git
folay push overlays
```

A remote that was down gets what it missed. If two of them have new commits, folay merges them, and `folay status` names what clashes. Each can have its own branch and triggers, be for reading or writing only, or be a fallback. See `folay config --help`.

Run `folay --help` to see all commands, and run `folay config --origin` to show every setting and where it comes from.

## Ordinary folders

Run `folay init` in an ordinary folder before adding layers. Folay keeps its private index and records in the user configuration directory. The folder stays outside Git. Register each folder by its own path with `folay service install .`. Choose a narrow source directory and add only the files you mean to share.

## Cleanup

A job pairs an action with events and optional conditions. Save it locally, then preview it.

```sh
folay config --to local cleanup.scratch '{remove="scratch", idle="7d", on=["idle"]}'
folay clean
folay --dry-run clean scratch
folay --dry-run watch .
```

The watcher uses the newest modification time in the tree, including directories. Reading a file doesn't reset the clock. Removal is permanent and limited to unmanaged paths inside the project. Folay refuses tracked paths, known overlay files, nested repositories and targets reached through symlinks. New arrivals can interrupt a removal partway through.

Use `folay clean NAME` for a manual run or `folay clean --on event:finished` from any scheduler, webhook receiver or build tool. To extend cleanup, set `run` to an argument list. A `check` command can decide whether the action runs. Both run in the project with your permissions. Review settings before accepting them, especially with automatic acceptance enabled.

```toml
[cleanup.recycle]
on = ["present:finished", "signal:usr1", "event:finished"]
absent = "busy"
check = ["my-tool", "ready"]
run = ["my-tool", "recycle"]
```

Run `folay clean --help` for timers, path changes, Git events and Unix signals. A running watcher sleeps between events and deadlines. It periodically checks for missed changes and polls Git remotes for news.

## Git history

This example keeps the last 30 days and at least 20 recent commits on a layer's checked-out branch, then runs local Git garbage collection. Use a dedicated branch or repository for files that need a different retention policy. A layer's `dir` limits placement. A Git rewrite affects **every directory on the branch**.

```toml
[cleanup.compact]
on = ["1d"]
history = { layer = "mine", branch = "main", older = "30d", keep = 20, push = ["origin", "backup"], gc = true }
```

Preview with `folay --dry-run clean compact`. Sync all writers and upgrade them before the first rewrite. Folay collapses the old commits into one snapshot and preserves the current tree. Commit IDs change. `keep = 0` alone resets history to one snapshot. Use `history = { layer = "mine", gc = true }` for GC alone. Use `project = true` in place of `layer` only to target the project's own Git repository.

List all participating remotes in `push`. Folay checks matching tips and uses an explicit force-with-lease for each destination. Separate servers cannot update atomically. If one refuses, resolve the issue and rerun the same job. A peer can adopt a rewrite when its old tip and tree are still represented. Otherwise preserve local edits and reconcile manually or restore a fresh checkout. Other branches, tags, worktrees, reflogs and server retention can keep old objects alive.

Git uses your normal credential helpers and SSH agent. For a different helper chain, use a local setting such as `folay config --to local 'layer.mine.git."credential.helper"' '["", "manager", "custom"]'`. The empty string clears inherited helpers. Git also supports URL-specific keys such as `"credential.https://example.org.helper"`. Use `layer.mine.env.SSH_AUTH_SOCK` for a different agent. Keep tokens out of URLs, config and command arguments.

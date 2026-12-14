# forge-bot for Emacs

Browse thread status, live run output, token statistics, role templates, and human
notifications in Emacs. Operators can also manage agents and running threads.

## Install

Use Emacs 28.1 or newer and a forge-bot server built from this revision or later.
Run `M-x package-install-file` and select `forge-bot.el/forge-bot.el` from the
repository. Set the URL to your forge-bot dashboard in your Emacs configuration.

```elisp
(setq forge-bot-url "https://bot.example.org"
      forge-bot-recipient "my-forge-login")
```

The default URL is `http://127.0.0.1:8080`. The recipient is optional. If it
is unset, Emacs prompts for the human login when you open the inbox.

If an older server is missing a JSON endpoint for admin, run details, roles,
or statistics, the Emacs view links to the corresponding browser page. Upgrade
the server to use these views inside Emacs.

## Use

Start with `M-x forge-bot` (or directly open a view with
`M-x forge-bot-statistics`, `M-x forge-bot-role`, `M-x forge-bot-notifications`, or
`M-x forge-bot-admin`). These keys and commands apply inside forge-bot buffers.

| Key | Command | Description |
| --- | --- | --- |
| `s` | `forge-bot` | Open thread status |
| `S` | `forge-bot-statistics` | Open token and cache statistics |
| `r` | `forge-bot-role` | Show agent prompts, including Navigator initial and follow-up templates, and the Human role |
| `n` | `forge-bot-notifications` | Open the notification inbox |
| `a` | `forge-bot-admin` | Open operator controls |
| `g` | `forge-bot-refresh` | Refresh the current view |
| `f` | `forge-bot-filter` | Search status by issue, PR, or comment URL, group statistics by model, repository, or thread, change inbox recipient, or choose an admin repository |
| `RET` | `forge-bot-open` | Show the selected thread's run history or visit the selected notification |
| `b` | `forge-bot-browse` | Visit the selected thread or notification on the forge |
| `TAB` / `S-TAB` | `forward-button` / `backward-button` | Move between actions on a page |
| `q` | `quit-window` | Close the current view |

When the tab line is free, each view shows a summary and key hints above
the contents. The status counts follow the active search. State labels,
headings and actions use your theme's faces. Use `M-x customize-group RET
forge-bot RET` to adjust them.

In thread status, **Context** shows the percentage of the model’s context
window in use. Idle rows show the peak from the most recent finished run.
Running and queued rows show the latest reading, as do older runs without
a saved peak. A dash (—) means no reading is available.

Visible status, active run details, statistics, and inbox buffers refresh
automatically. Set `forge-bot-auto-refresh` to `nil` for manual refresh.
The inbox shows the server's retained notifications. Browser and mobile Web
Push subscriptions are managed on the Web UI's Notifications page.

## Completing mentions in Forge

Load the client in your Emacs configuration with `(require 'forge-bot)`.
In a post opened with `M-x forge-create-post`, type `@` to preview agent
logins in the echo area. Type part of a name and press `M-TAB`
(`completion-at-point`) to complete it. Automatic completion frontends can
also use these candidates.

After the login, type a space and `--` to see launch options. For example,
complete `--agent=c` to `--agent=codex` if Codex is available. Options belong
on the same line before the instructions.

Type `--model=` to preview model IDs reported by agents, then type part of
an ID and press `M-TAB` to complete it. A preceding `--agent=` limits these
suggestions to that adapter. Previously reported models may no longer be
available. You can always type an ID manually or set `forge-bot-mention-models`
to a list of additional IDs, including on older servers without model hints.

Each Forge post fetches completion data once in the background from the
dashboard's public JSON summary. Completion sends no post text and needs
no operator token.

## Operator credentials

When the server enables admin authentication, store the dedicated operator
token in a file configured in Emacs `auth-sources`, such as `~/.authinfo.gpg`.
Use the dashboard's host and numeric port.

```text
machine bot.example.org port 443 login operator password YOUR_ADMIN_TOKEN
```

Connect to an authenticated dashboard over HTTPS. Admin buttons support
cooldown resets, ranking changes, termination of active runs, and bot-wide or
repository-specific adapter, model, and effort settings. Model completion uses
the server's catalog. Select **Custom model…** to enter an ID that the
catalog does not list, including for agents without model discovery.

Choose **Create agent user** in `M-x forge-bot-admin`. If the server needs
[provisioning setup](../README.md#admin-page), Emacs explains what to configure.
Otherwise, enter the new Forgejo login, email and Linux
username, then confirm. Copy the reviewer configuration, including the new
Forgejo token, from the temporary buffer into your private TOML file.
Press `q` to kill the buffer. Grant repository access before restarting forge-bot.

## Tests

Run the client regressions from the repository root.

```sh
emacs -Q --batch -L forge-bot.el -l forge-bot.el/forge-bot-tests.el \
  -f ert-run-tests-batch-and-exit
```

The two header redisplay tests require a graphical frame. Start Emacs
with the test file loaded and run `M-x ert RET t RET` to include them.

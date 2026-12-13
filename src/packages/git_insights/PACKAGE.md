# Git insights

Commit graph, contribution calendar and commit frequency (PLAN-v5 §4).

- **Graph**: every project's commit graph across branches and worktrees (detached worktree HEADs too), drawn in
  lanes, each commit coloured by the git profile whose e-mail made it, branch names on their commits.
- **Calendar and frequency**: per day and week, per profile, per project, per host; current and longest streak,
  busiest hour (the author's own time) and weekday, top projects. Filters: profile, host, project, date range.
- **Data**: local repos (`git log --all`, up to 20 000 commits per repo, cached in SQLite and read again only when
  their refs move) plus the GitHub and GitLab activity of every account signed in with the `git` package, so
  commits made on other machines count too (a day counts the most either side saw per host, so pushed commits are
  not counted twice). Bitbucket Cloud has no activity API: best effort from the commits endpoint
  (`/2.0/repositories/{workspace}/{repo}/commits`) of the repos the account owns that changed in the period (newest
  30, up to 5 pages of commits each, read back to the start of the period), counting commits whose author e-mail is
  one of the account's verified ones (or whose author is the account); a repo that did not change is answered from a
  cache. Its local clones count too, as for every host.

## Needs

`git`

## What it adds

- Window: the **Insights** page (calendar, numbers, bars per profile / project / host, hours, the graph).
- MCP: `commit_stats {projectId?, profile?, host?, since?, until?, weeks?, refresh?}`.
- HTTP: `GET /api/insights`, `GET /api/insights/graph?project=`, `POST /api/insights/refresh`.
- Tables: `insights_commits`, `insights_remote`, `insights_state` (emptied by uninstall with `delete: true`).
- Background: reads the repos every `refresh_minutes`, the hosts every 6 hours.

## Config (`packages/git-insights.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `calendar_weeks` | whole number | `52` | weeks the calendar shows |
| `authors` | map | `{}` | other e-mail -> the e-mail it counts as (one person, several addresses) |
| `refresh_minutes` | whole number | `30` | minutes between reads of the repos |
| `remote` | yes / no | `true` | also count commits GitHub / GitLab / Bitbucket report for signed-in accounts |

Never a secret value: only vault names.

## Setup

None: ready on install.

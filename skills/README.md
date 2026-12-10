# MistLib skills for AI agents

Instructions that let a coding agent add MistLib to a project from the existing samples, pick the
right package and version, and report what it actually verified. Each directory is one skill in
the [Agent Skills](https://agentskills.io) format: a `SKILL.md` with `name` and `description`
front matter.

| Skill | Use it when |
| --- | --- |
| [mistlib-getting-started](mistlib-getting-started/SKILL.md) | Adding MistLib to a browser, Node-bundled web app, or native app, or getting two peers to exchange a first message |
| [mistlib-unity](mistlib-unity/SKILL.md) | Adding MistLib to a Unity project, connecting Unity to a browser, or checking repeated Play Mode sessions |

To install, copy the skill directories into the directory your agent reads skills from, for
example `.claude/skills/` (Claude Code) or `.agents/skills/` in your project. Copy from the same
release tag as the engine you pin, because the version facts in the skills change between releases.

The skills follow [COMPATIBILITY.md](../COMPATIBILITY.md) and the READMEs. If they disagree,
COMPATIBILITY.md wins; please report the mismatch. `cargo test -p mistlib-core --test agent_skills`
checks that the version pins, package names and links in the skills match COMPATIBILITY.md,
`llms.txt` and the three READMEs.

[llms.txt](../llms.txt) is the short, single-file summary for agents that do not load skills.

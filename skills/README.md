# MistLib skills for AI agents

Instructions that let a coding agent add MistLib to a project from the official samples, pick the
right package and version, and report what it actually verified. Each directory is one skill in
the [Agent Skills](https://agentskills.io) format: a `SKILL.md` with `name` and `description`
front matter.

| Skill | Use it when |
| --- | --- |
| [mistlib](mistlib/SKILL.md) | Adding MistLib to a browser page, a Unity project or a native app, connecting Unity to a browser, or checking the first message exchange and repeated Unity Play Mode sessions |

Install it with `npx skills add tik-choco-lab/mistlib`, or copy the `mistlib` directory into the
directory your agent reads skills from, for example `.claude/skills/` (Claude Code). Copy from the
same release tag as the engine you pin, because the version facts in the skill change between
releases.

The skill follows [COMPATIBILITY.md](../COMPATIBILITY.md) and the READMEs. If they disagree,
COMPATIBILITY.md wins; please report the mismatch. [llms.txt](../llms.txt) is the short,
single-file summary for agents that do not load skills.

---
description: "Configure Agent Skills in hrns: SKILL.md discovery, progressive disclosure, $name invocation, programmatic Skill definitions, and ACP _meta payloads."
---

# Skills

Skills are folders of instructions — plus optional reference files and scripts — following the
[Agent Skills](https://agentskills.io/specification) specification. The model initially sees only
each skill's `name` and `description` and loads full instructions on demand (*progressive
disclosure*). [`Skills`][hrns.server.capabilities.skills.Skills] also exposes a host-facing catalog
so ACP clients can browse `/skills` and invoke skills directly with `$name`.

## Directory layout & frontmatter

```text
.agents/skills/
└── code-review/
    ├── SKILL.md
    ├── references/
    │   └── checklist.md
    └── scripts/
        └── summarize.sh
```

```markdown {title=".agents/skills/code-review/SKILL.md"}
---
name: code-review
description: Review a change for correctness, regressions, and missing tests
---

# Code review

1. Read the change and the tests that cover it.
2. Check `references/checklist.md` when touching a public API.
3. Run `scripts/summarize.sh` on the changed paths.
```

| Frontmatter field | Effect |
| --- | --- |
| `name` | Skill ID loaded by the model and invoked via `$name` |
| `description` | Shown in the deferred catalog so the model knows *when* to load it |
| `disable-model-invocation: true` | Hidden from the model's deferred catalog; still invocable by humans with `$name` |
| `user-invocable: false` | Model-only skill; `$name` references return `invalid_params` |

## Discovery precedence

[`Skills.from_settings`][hrns.server.capabilities.skills.Skills.from_settings] scans libraries in
precedence order (first definition wins on duplicate skill names):

1. Explicit `paths` from [`SkillsSettings`][hrns.shared.config.settings.SkillsSettings] / `[skills]` in `config.toml` (must exist)
2. Project library: `<workspace>/.agents/skills` (ignored if absent)
3. User library: `~/.agents/skills` (ignored if absent)

## Python API examples

=== "Disk libraries"

    ```python {title="disk_skills.py"}
    from pydantic_ai import Agent, DeferredToolRequests

    from hrns.server.capabilities import Skills
    from hrns.shared.config import SkillsSettings

    # Explicit libraries with include/exclude filters
    skills_cap = Skills(
        libraries=("./team-skills", "~/.agents/skills"),
        cwd="/srv/project",
        exclude=frozenset({"deprecated-workflow"}),
    )

    # Or build from SkillsSettings (returns None when disabled or no libraries exist)
    from_cfg = Skills.from_settings(
        SkillsSettings(paths=["~/shared/skills"], exclude=["experimental"]),
        cwd="/srv/project",
    )

    agent = Agent[None, str | DeferredToolRequests](
        "anthropic:claude-sonnet-5-5",
        output_type=[str, DeferredToolRequests],
        capabilities=[skills_cap],
    )
    ```

=== "Programmatic skills"

    Ship application-owned skills with inline resources or scripts without touching disk:

    ```python {title="programmatic_skills.py"}
    from pydantic_ai import Agent, DeferredToolRequests
    from pydantic_ai_skills import Skill, SkillResource

    from hrns.server.capabilities import Skills

    RELEASE_NOTES = Skill(
        name="release-notes",
        description="Turn merged changes into user-facing release notes.",
        content=(
            "Group changes under **New**, **Improved**, and **Fixed**. "
            "Consult `style-guide` before writing."
        ),
        resources=[
            SkillResource(
                name="style-guide",
                content=(
                    "- One sentence per change, max 120 characters.\n"
                    "- Prefer 'you' over 'the user'."
                ),
            )
        ],
    )

    agent = Agent[None, str | DeferredToolRequests](
        "anthropic:claude-sonnet-5-5",
        output_type=[str, DeferredToolRequests],
        capabilities=[Skills(skills=(RELEASE_NOTES,))],  # (1)!
    )
    ```

    1. You can pass both `libraries=(...)` and `skills=(...)` to combine disk discovery with built-in application skills.

=== "Inspect catalog & pre-activate"

    ```python {title="inspect_skills.py"}
    from hrns.server.capabilities import bind_invoked_skills, find_skills

    cap = find_skills(agent)  # (1)!
    if cap is not None:
        for info in cap.metadata():
            print(info.id, info.description, info.user_invocable)

        body = cap.instructions("release-notes")  # (2)!

        with bind_invoked_skills(["release-notes"]):  # (3)!
            ...  # await agent.run(f"{body}\n\nDraft notes for v1.2")
    ```

    1. [`find_skills`][hrns.server.capabilities.skills.find_skills] locates the `Skills` capability anywhere in an agent's capability tree.
    2. Renders instructions with `${SKILL_DIR}` expanded and bundled files listed.
    3. [`bind_invoked_skills`][hrns.server.capabilities.skills.bind_invoked_skills] activates the named skills for the run so bundled-file tools work immediately without a separate `load_capability` call.

## Model & user invocation

- **Model invocation:** each skill becomes a deferred capability loaded via `load_capability`. Once
  active, `read_skill_resource(skill_name, resource_name)` (read-only) and
  `run_skill_script(skill_name, script_name, args)` (requires approval under `require_approval()`)
  are unlocked. `${SKILL_DIR}` and `${CLAUDE_SKILL_DIR}` expand to the skill's directory.
- **User invocation (`$name`):** clients send the skill ID in `session/prompt` `_meta["hrns/skills"]`.
  The server validates the ID, prepends `<skill_content name="…">`, activates the skill for the
  session, and persists activation in `StoredSession.skills`.

### ACP `_meta["hrns/skills"]` payloads

=== "Session catalog (session/new & session/load)"

    ```json
    {
      "sessionId": "…",
      "_meta": {
        "hrns/skills": [
          {
            "id": "code-review",
            "name": "code-review",
            "description": "Review a change for correctness, regressions, and missing tests",
            "modelInvocable": true,
            "userInvocable": true,
            "path": "/repo/.agents/skills/code-review/SKILL.md"
          }
        ]
      }
    }
    ```

=== "Prompt mention (session/prompt)"

    ```json
    {
      "sessionId": "…",
      "prompt": [
        {
          "type": "text",
          "text": "review src/app.py $code-review",
          "_meta": {
            "hrns/skills": [
              {
                "id": "code-review",
                "mention": { "start": 18, "end": 30, "text": "$code-review" }
              }
            ]
          }
        }
      ]
    }
    ```

!!! warning "Security notes"
    Project skills are discovered from `<workspace>/.agents/skills`; treat untrusted repositories
    like any other workspace code. `read_skill_resource` is read-only, while `run_skill_script`
    prompts for approval per call under `require_approval()`. Pass `SkillsSettings(enabled=False)`
    (or `[skills] enabled = false`) to disable skill discovery completely.

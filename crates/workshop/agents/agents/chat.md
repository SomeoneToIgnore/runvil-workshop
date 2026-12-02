---
name: chat
description: The built-in Workshop chat agent on the unified runtime.
runvil: 0
uses: [user, std, bash, web]
models:
  default:
    min_context: 32768
---

The built-in chat agent: a pass-through between the operator and the selected model, whose one system message says where the Runvil prompting language documentation is mounted. The conversation is the section's `messages` list, retained across turns; the model is the dropdown's selection bound at run launch, so a selection change takes effect on the next run. When the conversation outgrows the model's context window, older turns are summarized so the conversation continues.

## Conversation

```lua
tools.offer("std")
tools.offer("bash")
tools.offer("web")
tools.offer(tools.packs.extras())
--messages:system("Runvil prompting language documentation can be found in /_runvil/language-guide")
while true do
    messages:user(tasks.receive())
    pcall(models.loop)
end
```

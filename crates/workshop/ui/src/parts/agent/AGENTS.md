# Agent Window UI

- **Everything is inspectable**: the agent window must give the user a way to see every thinking block, every tool call, and every tool input, output, and error. Each item either expands inline to show its full contents or jumps directly to the underlying artifact (for example, clicking a successful `Read` row opens the file in the editor at the starting line of that read, while a failed `Read attempted` row expands inline to show its arguments and error text).
- **Collapsed by default and accumulated**: thinking blocks and tool calls start collapsed by default and accumulate into `Explored ...` groups with a hover-only caret, expanding only when the user clicks.

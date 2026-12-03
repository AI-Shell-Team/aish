# AISH

The interactive shell the user types into, and the state that session holds.

## Language

**Shell session**:
The long-lived interactive shell the user types into. Source of truth for shell state.
_Avoid_: PTY, persistent bash, backend

**Shell state**:
The shell session's current directory, exported environment, and directory stack.
_Avoid_: builtin state, prompt state, a second state owned by AISH

**API dialect**:
The HTTP wire protocol AISH uses to talk to an LLM endpoint: OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, or Google Generative AI. It is independent of the provider and the model.
_Avoid_: API type, vendor protocol

**Provider**:
The service an endpoint belongs to (OpenAI, Anthropic, Google, or a third-party gateway). It supplies display and metadata; it does not choose the API dialect.
_Avoid_: using "provider" as a synonym for API dialect

**Protocol selection (`api`)**:
The explicit configuration that chooses an API dialect for the configured endpoint. The default, `auto`, infers the dialect from the model and endpoint host.
_Avoid_: account, adapter

#!/bin/sh
set -eu
fail() { echo "$1" >&2; exit 91; }
[ "$PWD" != "$LUMVISE_GENERATION_FIXTURE/project" ] || fail 'project config exposed'
case "$0" in
  */codex)
    [ "$CODEX_HOME" != "$LUMVISE_GENERATION_FIXTURE/user-codex" ] || fail 'personal CODEX_HOME exposed'
    cmp "$CODEX_HOME/auth.json" "$LUMVISE_GENERATION_FIXTURE/user-codex/auth.json" || fail 'Codex login missing'
    if grep -q 'mcp_servers\|lovable' "$CODEX_HOME/config.toml"; then fail 'personal MCP server exposed'; fi
    grep -q 'test-engine' "$CODEX_HOME/config.toml" || fail 'engine settings lost'
    for arg do
      [ "$arg" != '-C' ] && [ "$arg" != '--cd' ] || fail 'project cwd override exposed'
    done
    ;;
  */claude)
    strict=false
    empty=false
    for arg do
      [ "$arg" != '--strict-mcp-config' ] || strict=true
      [ "$arg" != '{"mcpServers":{}}' ] || empty=true
    done
    "$strict" && "$empty" || fail 'personal Claude MCP config exposed'
    [ -r "$CLAUDE_CONFIG_DIR/.credentials.json" ] || fail 'Claude login home lost'
    ;;
esac
# Match headless CLIs that read additional input before generating their answer.
cat > /dev/null
printf '%s\n' '{"result":"generated summary"}'

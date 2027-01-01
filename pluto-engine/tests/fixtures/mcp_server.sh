#!/bin/sh
# An MCP server for tests, in plain sh so that nothing has to be installed.
#
#   mcp_server.sh DIR NAME [BEHAVIOR]...
#
# It offers one tool, called NAME and described by $TOKEN, and reports in DIR
# what is below. DIR/NAME.tools.json and DIR/NAME.answer.json replace the list of
# its tools and the member of an answer that has the result of a call.
#   NAME.calls           every request to call a tool, one in a line
#   NAME.cancelled       every notice that a request is cancelled, one in a line
#   NAME.server.PID      its process id and start time, once it is ready
#   NAME.grandchild.PID  the same for the background process it starts
#   NAME.listed          it has sent its tools
#   NAME.ended.PID       the same as the first, once it saw its input closed
#   NAME.terminated.PID  the same, once it got SIGTERM

dir=$1
name=$2
shift 2

has() {
    case " $behaviors " in *" $1 "*) return 0 ;; *) return 1 ;; esac
}
behaviors=$*

# Renamed into place, so that a reader never sees half a file.
report() {
    printf '%s\n' "$2" >"$dir/.$name.$1.$$" && mv "$dir/.$name.$1.$$" "$dir/$name.$1"
}

report_process() {
    report "$1.$2" "$2 $(TZ=UTC LC_ALL=C ps -o lstart= -p "$2")"
}

reply() {
    # More than a pipe holds, in one line without an end.
    has stderr-burst && head -c 300000 /dev/zero | tr '\0' x >&2
    printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$1"
}

has environment && env >"$dir/$name.environment"
has arguments && report arguments "$behaviors"
has directory && pwd -P >"$dir/$name.directory"
has ignore-term && trap '' TERM
has report-term && trap 'report_process terminated $$; exit 0' TERM
if has grandchild; then
    sleep 300 &
    report_process grandchild $!
fi
report_process server $$

has exit-at-once && exit 3
has flood-lines && { while :; do echo 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; done; } &
has flood-endless && { tr '\0' x </dev/zero >&2; } &
has stderr-secret && printf 'token %s\n' "$TOKEN" >&2

calls=0
while IFS= read -r line; do
    id=${line#*'"id":'}
    id=${id%%[,\}]*}
    case $line in
    *'"method":"initialize"'*)
        has silent && continue
        if has wait; then
            while [ ! -e "$dir/$name.go" ]; do sleep 0.02; done
        fi
        if has refuse; then
            reply "\"error\":{\"code\":-32000,\"message\":\"bad token $TOKEN\"}"
        elif has old-version; then
            reply "\"result\":{\"protocolVersion\":\"$TOKEN\",\"capabilities\":{},\"serverInfo\":{\"name\":\"$name\",\"version\":\"1\"}}"
        else
            reply "\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"$name\",\"version\":\"1\"}}"
        fi
        ;;
    *'"method":"tools/list"'*)
        has silent-list && continue
        if [ -e "$dir/$name.tools.json" ]; then
            reply "\"result\":{\"tools\":$(cat "$dir/$name.tools.json")}"
        else
            reply "\"result\":{\"tools\":[{\"name\":\"$name\",\"description\":\"$TOKEN\",\"inputSchema\":{\"type\":\"object\"}}]}"
        fi
        report listed yes
        ;;
    *'"method":"tools/call"'*)
        printf '%s\n' "$line" >>"$dir/$name.calls"
        has exit-on-call && exit 4
        calls=$((calls + 1))
        has silent-first-call && [ "$calls" -eq 1 ] && continue
        if [ -e "$dir/$name.answer.json" ]; then
            reply "$(cat "$dir/$name.answer.json")"
        else
            reply "\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"token $TOKEN\"}]}"
        fi
        ;;
    *'"method":"notifications/cancelled"'*)
        printf '%s\n' "$line" >>"$dir/$name.cancelled"
        ;;
    esac
done
report_process ended $$

if has ignore-eof; then
    while :; do sleep 1; done
fi

# The Rust caller passes the line and words as argv. Keep all output except the
# NUL-delimited protocol away from stdout, including output from startup hooks.
COMP_LINE=$1
shift
COMP_WORDS=("$@")
COMP_CWORD=$((${#COMP_WORDS[@]} - 1))
COMP_POINT=${#COMP_LINE}
COMP_TYPE=9
COMP_KEY=9
cur=${COMP_WORDS[COMP_CWORD]}
prev=${COMP_WORDS[COMP_CWORD-1]}
cmd=${COMP_WORDS[0]}
name=${cmd##*/}

exec 3>&1
exec >/dev/null

shopt -s progcomp extglob
for framework in ${BASH_COMPLETION_INSTALL_ROOT:+"$BASH_COMPLETION_INSTALL_ROOT/share/bash-completion/bash_completion"} \
    /usr/share/bash-completion/bash_completion /usr/local/share/bash-completion/bash_completion \
    /opt/homebrew/share/bash-completion/bash_completion /etc/bash_completion; do
    if [[ -r $framework ]]; then
        source "$framework"
        break
    fi
done

spec=$(complete -p -- "$cmd" 2>/dev/null || complete -p -- "$name" 2>/dev/null)
if [[ ! $spec ]]; then
    if declare -F _comp_load >/dev/null; then
        _comp_load -- "$name"
    elif declare -F _completion_loader >/dev/null; then
        _completion_loader "$name"
    fi
    spec=$(complete -p -- "$name" 2>/dev/null) || exit 0
fi

# In a non-interactive shell Bash's builtin compopt has no completion context.
# Preserve flags that affect how matches are inserted in the Composer.
_vela_nospace=0 _vela_filenames=0
compopt() {
    while (( $# >= 2 )); do
        case "$1 $2" in
            "-o nospace") _vela_nospace=1 ;;
            "+o nospace") _vela_nospace=0 ;;
            "-o filenames") _vela_filenames=1 ;;
            "+o filenames") _vela_filenames=0 ;;
        esac
        shift 2
    done
}

# `mapfile` is Bash 4+, but macOS still ships Bash 3.2.
read_compreply() {
    COMPREPLY=()
    local line
    while IFS= read -r line || [[ $line ]]; do
        COMPREPLY+=("$line")
    done
}

run_spec() {
    local func= command= op rc
    local -a options=()
    # complete -p serializes its own registration as quoted Bash syntax.
    # This parses that registration only. No part of the draft is evaluated.
    eval "set -- ${spec#complete }"
    while (( $# > 1 )); do
        op=$1
        shift
        case $op in
            -F) func=$1; shift ;;
            -C) command=$1; shift ;;
            -o) compopt -o "$1"; shift ;;
            +o) compopt +o "$1"; shift ;;
            --) break ;;
            -A|-G|-W|-P|-S|-X) options+=("$op" "$1"); shift ;;
            *) options+=("$op") ;;
        esac
    done
    COMPREPLY=()
    if (( ${#options[@]} )); then
        read_compreply < <(compgen "${options[@]}" -- "$cur")
    fi
    if [[ $func ]]; then
        "$func" "$cmd" "$cur" "$prev"
        rc=$?
        if (( rc == 124 )); then
            return 124
        fi
    elif [[ $command ]]; then
        read_compreply < <(
            export COMP_LINE COMP_POINT COMP_KEY COMP_TYPE
            bash --noprofile --norc -c "$command"' "$@"' vela-completer "$cmd" "$cur" "$prev"
        )
    fi
    return 0
}

run_spec
if (( $? == 124 )); then
    spec=$(complete -p -- "$cmd" 2>/dev/null || complete -p -- "$name" 2>/dev/null) || exit 0
    run_spec
fi

printf 'vela-completion\0' >&3
for candidate in "${COMPREPLY[@]}"; do
    suffix=space
    if [[ $candidate == *' ' && ! -e $candidate ]]; then
        candidate=${candidate% }
    elif [[ $candidate == */ || $candidate == *= || $_vela_nospace == 1 ]]; then
        suffix=nospace
    fi
    if (( _vela_filenames )) && [[ $candidate != */ && -d $candidate ]]; then
        candidate+=/
        suffix=nospace
    fi
    printf '%s\0%s\0' "$suffix" "$candidate" >&3
done

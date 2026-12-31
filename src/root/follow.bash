if [[ $OSTYPE == darwin* ]]; then
    # Terminals on macOS start login shells, which is where Homebrew sets PATH.
    [[ -r /etc/profile ]] && source /etc/profile
    for __trove_profile in ~/.bash_profile ~/.bash_login ~/.profile; do
        [[ -r $__trove_profile ]] && source "$__trove_profile" && break
    done
    unset __trove_profile
else
    [[ -r ~/.bashrc ]] && source ~/.bashrc
fi
# PS0 came with 4.4.
if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
    __trove_ready() { echo 1 >| "$TROVE_CONTROL/idle"; }
    __trove_busy() { : >| "$TROVE_CONTROL/idle"; : >| "$TROVE_CONTROL/folder"; }
    __trove_follow() {
        local folder
        bind '"\e[7772~": ""'
        [[ -s $TROVE_CONTROL/idle && -s $TROVE_CONTROL/folder ]] || return
        IFS= read -r -d '' folder < "$TROVE_CONTROL/folder" || return
        : >| "$TROVE_CONTROL/folder"
        [[ -z $READLINE_LINE ]] && builtin cd -- "$folder" && bind '"\e[7772~": accept-line'
    }
    if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
        PROMPT_COMMAND+=(__trove_ready)
    else
        PROMPT_COMMAND="${PROMPT_COMMAND-}"$'\n'__trove_ready
    fi
    PS0='$(__trove_busy)'${PS0-}
    PS2='$(__trove_busy)'${PS2-}
    # Readline draws a new prompt only for an accepted line, so the key Trove sends runs the
    # follow and then accepts the empty line.
    bind -x '"\e[7771~": __trove_follow'
    bind '"\e[7770~": "\e[7771~\e[7772~"'
fi

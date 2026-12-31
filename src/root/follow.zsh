# macOS names the history file after ZDOTDIR in /etc/zshrc.
[[ $HISTFILE == $ZDOTDIR/* ]] && HISTFILE=$TROVE_ZDOTDIR/.zsh_history
ZDOTDIR=$TROVE_ZDOTDIR
[[ -r $ZDOTDIR/.zshenv ]] && source "$ZDOTDIR/.zshenv"
[[ -o login && -r $ZDOTDIR/.zprofile ]] && source "$ZDOTDIR/.zprofile"
[[ -r $ZDOTDIR/.zshrc ]] && source "$ZDOTDIR/.zshrc"
autoload -Uz add-zsh-hook
__trove_ready() { echo 1 >| "$TROVE_CONTROL/idle" }
__trove_busy() { : >| "$TROVE_CONTROL/idle"; : >| "$TROVE_CONTROL/folder" }
__trove_follow() {
    local folder
    [[ -s $TROVE_CONTROL/idle && -s $TROVE_CONTROL/folder ]] || return
    IFS= read -r -d '' folder < "$TROVE_CONTROL/folder" || return
    : >| "$TROVE_CONTROL/folder"
    [[ -z $PREBUFFER$BUFFER ]] && builtin cd -- "$folder" && zle reset-prompt
}
add-zsh-hook precmd __trove_ready
add-zsh-hook preexec __trove_busy
trap __trove_follow WINCH

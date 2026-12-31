function __trove_ready --on-event fish_prompt
    echo 1 > "$TROVE_CONTROL/idle"
end
function __trove_busy --on-event fish_preexec
    true > "$TROVE_CONTROL/idle"
    true > "$TROVE_CONTROL/folder"
end
function __trove_follow --on-signal WINCH
    test -s "$TROVE_CONTROL/idle"; and test -s "$TROVE_CONTROL/folder"; or return
    read -z -l folder < "$TROVE_CONTROL/folder"; or return
    true > "$TROVE_CONTROL/folder"
    commandline -b | string match -qr .; and return
    builtin cd -- "$folder"; and commandline -f repaint
end

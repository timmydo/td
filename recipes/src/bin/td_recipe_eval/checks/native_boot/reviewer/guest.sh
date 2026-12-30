# What the owner of a desktop does, and the forge of forge.sh.
set -e
staged=/var/lib/td-test/reviewer
box() { td-sandbox run reviewer -- sh -ec "$1"; }
dir='"$HOME/.config/td-reviewer"'
setup() {
  mkdir -p -m 700 "$HOME/.ssh" "$HOME/forge"
  cd "$HOME/forge"
  git init -q --bare -b main td.git
  git init -q -b main work
  cd work
  git config user.name td
  git config user.email td@localhost
  echo main > file
  git add file
  git commit -q -m main
  git push -q ../td.git main
  git checkout -q -b candidate
  echo topic > topic.txt
  git add topic.txt
  git commit -q -m topic
  git bundle create -q ../bundle main..candidate
  tip=$(git rev-parse candidate)
  prompt=$(printf 'Saw $0 in topic.txt.\nVERDICT approve')
  printf 'wanted refs/heads/work/topic %s %s %s %s\n%s' \
    "$tip" "$(git rev-parse main)" "$tip" "${#prompt}" "$prompt" > ../offer

  { td-sandbox create reviewer
    td-sandbox runtime reviewer native-glibc
    td-sandbox network reviewer host; } > "$HOME/create.log" 2>&1 || { cat "$HOME/create.log"; exit 1; }
  box 'mkdir -p "$HOME/.local/bin" "$HOME/.agy"; cat > "$HOME/.local/bin/td-review-probe"
    chmod 755 "$HOME/.local/bin/td-review-probe"' < "$staged-cli"
  box 'cat > "$HOME/td-builder"; chmod 755 "$HOME/td-builder"' < "$staged-builder"
  box 'mkdir -m 700 "$HOME/.ssh"; ssh-keygen -q -t ed25519 -N "" -f "$HOME/.ssh/forge-review"
    cat "$HOME/.ssh/forge-review.pub"' > "$HOME/forge/key.pub"
  printf 'restrict,command="/bin/sh %s-forge" %s\n' "$staged" "$(cat "$HOME/forge/key.pub")" \
    >> "$HOME/.ssh/authorized_keys"
  chmod 600 "$HOME/.ssh/authorized_keys"
  box 'cat > "$HOME/.ssh/config"' <<END
Host stand-in
  HostName 127.0.0.1
  User $(id -un)
  StrictHostKeyChecking accept-new
  LogLevel ERROR
END
  box 'mkdir -p "$HOME/.config"; mkdir -m 700 '"$dir"'
    printf "%s\n" "forge stand-in" "project td.git" "key $HOME/.ssh/forge-review" \
      "builder $HOME/td-builder" "command td-review-probe --no-config --color never --no-filename --no-line-number --replace {prompt} -- .+ topic.txt" "state .agy" \
      "model stand-in" "effort high" > '"$dir"'/reviewer.conf'
}
check() { box "td-forge reviewer check $dir"; }
once() {
  box "td-forge reviewer serve $dir once" > "$HOME/once.log" 2>&1 || { cat "$HOME/once.log"; exit 1; }
  echo "$(cat "$HOME/forge/verdict") $(cat "$HOME/forge/text")"
}
# Wait until what a command says has a line like the first word.
until_says() {
  want=$1 n=0
  shift
  until "$@" 2>&1 | grep -q "$want"; do
    n=$((n + 1))
    [ $n -lt 120 ] || { "$@"; tail -n 5 /var/log/svc/forge-reviewer.log; exit 1; }
    sleep 1
  done
}
# The same through td-svc, from turning it on to its end.
service() {
  until_says '^forge-reviewer skipped' td-svc status forge-reviewer
  cd "$HOME/forge"
  rm -f verdict text report
  mv offered offer
  # A wrong name leaves nothing.
  ! td-forge reviewer enable --sandbox typo 2> /dev/null || exit 1
  td-forge reviewer status | grep '^sandbox\|^reviewer:'
  td-forge reviewer enable --sandbox reviewer
  until_says approve cat verdict
  until_says '^last review: .* approve refs/heads/work/topic ' td-forge reviewer status
  td-forge reviewer status | grep '^sandbox\|^reviewer:'
  until_says . cat report
  td-forge reviewer enable
  td-forge reviewer disable
  until_says '^forge-reviewer skipped' td-svc status forge-reviewer
  td-forge reviewer status | grep '^sandbox\|^reviewer:'
  td-forge reviewer disable
}
"$1"

# The forge as a reviewer's key meets it: one push to review, then none.
cd "$HOME/forge" || exit 1
set -- $SSH_ORIGINAL_COMMAND
echo "$*" >> asked
case $1 in
review-next)
  if [ "$3" = test ] || ! mv offer offered; then
    [ "$3" = test ] || sleep 2
    echo none
  else
    cat offered
  fi ;;
review-bundle) cat bundle ;;
review-stands) echo stands ;;
git-upload-pack) exec git upload-pack td.git ;;
machine-report) cat > report ;;
review)
  cat > text
  echo "$6" > verdict ;;
*) exit 1 ;;
esac

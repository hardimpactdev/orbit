# Checks out the pinned Reverb server and installs its Composer packages, as the websocket user. A release whose checkout
# is at the ref with no tracked change and whose autoloader exists is kept.
# Args: release repository ref php composer. Prints `changed` or `unchanged`.
set -eu
release=$1 repository=$2 ref=$3 php=$4 composer=$5
export HOME="$(dirname "$release")/.home" COMPOSER_HOME="$(dirname "$release")/.home/composer"
mkdir -p "$COMPOSER_HOME"
if [ -f "$release/vendor/autoload.php" ] && [ "$(git -C "$release" rev-parse HEAD 2>/dev/null)" = "$ref" ] \
	&& git -C "$release" diff --quiet HEAD -- 2>/dev/null; then
	echo unchanged
	exit 0
fi
if [ ! -d "$release/.git" ]; then
	rm -rf "$release"
	git clone --quiet --no-checkout "$repository" "$release"
fi
git -C "$release" checkout --quiet --force "$ref"
cd "$release"
"$php" "$composer" install --no-dev --optimize-autoloader --no-interaction --no-progress --quiet
echo changed

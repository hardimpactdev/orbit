# Checks out the pinned Reverb server and installs its Composer packages, as the websocket user. A release whose checkout
# is at the ref with no tracked change and whose autoloader exists is kept. A new release is built under a staging name
# and renamed last, so a cut-off clone or install never shows at the release path and the next run starts over.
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
stage="$(dirname "$release")/.$(basename "$release").stage"
rm -rf "$stage"
git clone --quiet --no-checkout "$repository" "$stage"
git -C "$stage" checkout --quiet --force "$ref"
(cd "$stage" && "$php" "$composer" install --no-dev --optimize-autoloader --no-interaction --no-progress --quiet)
rm -rf "$release"
mv "$stage" "$release"
echo changed

# Makes the self-signed certificate of Reverb's registry endpoint on 127.0.0.1, once. Reverb trusts exactly this
# certificate (SSL_CERT_FILE); the Caddy that serves the node's sites reads the key through its group, so a kept key
# follows that group when another Caddy (an adopted one) takes over. Args: cert key group. Prints `changed` or `unchanged`.
set -eu
cert=$1 key=$2 group=$3
if [ -s "$cert" ] && [ -s "$key" ]; then
	if [ "$(stat -c %G "$key")" = "$group" ]; then
		echo unchanged
	else
		chown "root:$group" "$key"
		echo changed
	fi
	exit 0
fi
umask 077
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
	-subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1 \
	-keyout "$key.new" -out "$cert.new" 2>/dev/null
chown "root:$group" "$key.new"
chmod 0640 "$key.new"
chmod 0644 "$cert.new"
mv -f "$key.new" "$key"
mv -f "$cert.new" "$cert"
echo changed

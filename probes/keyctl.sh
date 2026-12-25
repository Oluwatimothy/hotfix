#!/bin/sh
# Makes keyctl.h: a certificate, a digest, and the digest signed with the certificate's key, which is then thrown away.
set -e
at=$(mktemp -d); trap 'rm -r "$at"' EXIT
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$at/key" -outform DER -out "$at/certificate" -days 36500 \
	-subj /CN=hotfix -addext keyUsage=digitalSignature 2>/dev/null
printf hotfix > "$at/text"
openssl dgst -sha256 -binary "$at/text" > "$at/digest"
openssl dgst -sha256 -sign "$at/key" -out "$at/signature" "$at/text"
{
	echo '/* Made by keyctl.sh. */'
	for one in certificate digest signature; do
		printf 'static const unsigned char %s[] = {\n' "$one"
		od -An -v -tu1 -w16 "$at/$one" | sed 's/  *\([0-9][0-9]*\)/ \1,/g; s/^ /\t/'
		echo '};'
	done
} > keyctl.h

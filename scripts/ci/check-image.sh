#!/bin/sh
# Reads `tar --numeric-owner -tvf image.tar` on stdin. Passes only for the
# binary, the CA bundle, an empty /var/lib/rupsd owned by 970:970, and the
# directories above those two paths.
awk '
function fail(m) { print "check-image: " m > "/dev/stderr"; bad = 1 }
BEGIN {
    anc["etc/"] = 1; anc["etc/ssl/"] = 1; anc["etc/ssl/certs/"] = 1
    anc["var/"] = 1; anc["var/lib/"] = 1
}
{
    name = $NF; sub(/^\.\//, "", name)
    kind = substr($1, 1, 1)
    if (kind == "d") {
        if (name == "var/lib/rupsd/") { state = 1; if ($2 != "970/970") fail("state dir owner " $2) }
        else if (!(name in anc)) fail("unexpected dir " name)
    } else if (kind == "-") {
        if (name == "rupsd") bin = 1
        else if (name == "etc/ssl/certs/ca-certificates.crt") ca = 1
        else fail("unexpected file " name)
    } else fail("unexpected entry " $0)
}
END {
    if (!bin) fail("missing rupsd")
    if (!ca) fail("missing CA bundle")
    if (!state) fail("missing var/lib/rupsd/")
    exit bad
}'

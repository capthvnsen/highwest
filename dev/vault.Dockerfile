# Test only: a gocryptfs vault image, pinned. Used by scripts/test-encrypted-mount.sh.
FROM alpine@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf
RUN apk add --no-cache gocryptfs=2.6.1-r7 fuse3=3.18.3-r0

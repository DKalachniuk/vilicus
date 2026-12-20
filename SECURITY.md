# Security policy

## Reporting a vulnerability

Please report security problems **privately** through GitHub:
[Report a vulnerability](https://github.com/drussilla/vilicus/security/advisories/new)
(the repository's **Security** tab → **Report a vulnerability**). Don't open a public issue,
discussion or pull request for it.

Include what you found, the build id (`vilicus build-info`, or hover the machine in the
sidebar), your operating system, and steps to reproduce. Leave out tokens, network keys,
pairing codes and terminal contents that aren't needed to show the problem.

This is a one-maintainer project: expect an acknowledgement within a week. Fixes go into the
next published build, and the advisory is published once that build is available.

## Supported versions

Only the newest published build gets fixes. Builds update themselves on Windows (see
[updates](docs/installation.md#updates)); on Linux, download the latest release.

## What Vilicus trusts

Anyone who can connect to a Vilicus background part can type into its sessions, which means
running commands as you on that machine. Read the [trust model](docs/security-model.md) before
exposing Vilicus beyond your own machines: it explains who can connect, what is encrypted,
what is stored, and what to do when a laptop or phone is lost.

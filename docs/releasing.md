# Releasing

Push a `v*` tag from an up-to-date `main`. CI builds every device and publishes
the images in a [GitHub release](https://github.com/samcday/pocketboot/releases).

```sh
git fetch origin
git tag -a v0.1.0 -m "pocketboot v0.1.0" origin/main
git push origin v0.1.0
```

Nothing is published if a check or a device build fails. Use "Re-run failed
jobs" on the run's Actions page.

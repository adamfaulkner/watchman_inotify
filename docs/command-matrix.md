# Command Matrix (To Be Captured)

This file will store real request/response examples between `jj` (via
`watchman_client`) and reference Watchman, then map each command to our
compatibility requirements.

## Target command set

- `version`
- `watch-project`
- `query`
- `trigger-list`
- `trigger`
- `trigger-del`

## Notes

- Capture payloads from:
- `jj debug watchman status`
- `jj debug watchman query-clock`
- `jj debug watchman query-changed-files`
- Include both successful and failure responses.

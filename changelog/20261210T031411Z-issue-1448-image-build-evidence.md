# Issue 1448: CLM-2717 image build outcome since PR #1201

Date: see the file name (UTC).

CLM-2717 says: "No image has built since PR #1201 and v0.35.0 was tagged
without one." The audit could not decide it because no CI record was
cited. This entry records one. It is evidence only: no workflow, CI step or
release gate changed (image and release automation is the owner's call, and
the standing rule is no PR CI for release or image builds).

Finding: the claim is true for `image.yml`. All 16 first-parent commits on
main from 6b08d0c9 (PR #1201) through 85d10151 (the PR #1225 merge, which is
what tag v0.35.0 points at) have one `image.yml` push run each, and all 16
concluded `failure`. The v0.35.0 tag run also failed, in the
`docker/build-push-action` step. The last success before the range is run
46121238587 on c0dd236c (parent side of #1201). The first success after the
range is run 46179086636 on 78e43567 (PR #1228, issue #1227, release build
depth).

Limit: this is a statement about `image.yml` runs. The container registry
was not checked, so "no image built for v0.35.0 by image.yml" is what is
shown, not "no image exists in any registry".

Query (read-only), then match each `headSha` against
`git log --first-parent 6b08d0c9^..v0.35.0`:

```
gh run list --workflow image.yml --limit 200 \
  --json databaseId,headSha,headBranch,event,conclusion,createdAt,url
```

Run URL pattern: `https://github.com/hypotheosis/okf_mcp/actions/runs/<id>`.

| Commit | PR | Run id | Event | Conclusion |
|---|---|---|---|---|
| 6b08d0c9 | #1201 | 46123143311 | push main | failure |
| 7d3393e8 | #1202 | 46126009034 | push main | failure |
| 1365100f | #1204 | 46128420090 | push main | failure |
| 42bd589e | #1206 | 46130094972 | push main | failure |
| e6a23b46 | #1208 | 46138335247 | push main | failure |
| ab9f32fb | #1209 | 46138365429 | push main | failure |
| d6d30e7e | #1210 | 46140621165 | push main | failure |
| 37529179 | #1211 | 46147810313 | push main | failure |
| cc0f3608 | #1214 | 46150861159 | push main | failure |
| e6c591ea | #1215 | 46151561062 | push main | failure |
| da1fb72e | #1217 | 46153840942 | push main | failure |
| 052ae1ab | #1218 | 46164660593 | push main | failure |
| 9957614d | #1220 | 46168561108 | push main | failure |
| 2701e5ba | #1222 | 46171438682 | push main | failure |
| c99ea5ad | #1224 | 46173778670 | push main | failure |
| 85d10151 | #1225 | 46174731372 | push main | failure |
| 85d10151 | tag v0.35.0 | 46174735354 | push tag | failure |
| 78e43567 | #1228 | 46179086636 | push main | success (first after) |

The suggested CI step that fails a tag release when no image was built is
not added here; it would change release automation and is left to the owner.

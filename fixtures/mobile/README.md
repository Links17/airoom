# Mobile launch fixture

Synthetic pair only. No image binaries, no generated package config, and no test output are included. The same static checks run on `before` and `after`. XML comments are not active references. Both revisions declare `flutter_test` from the Flutter SDK and omit `.dart_tool/package_config.json`.

## Running the fixture checks

Run `python3 fixtures/mobile/test_fixture.py -v` from the repository root. Python 3 with PyYAML runs all three checks. Without PyYAML the YAML check is skipped. The test materializes a temporary PNG for both the Flutter asset and the Android drawable. It also removes the drawable to verify that the missing resource is detected. The two snapshots alone are inputs to a verifier and do not constitute a buildable Flutter application.

## Static evidence

Shared expectations:

- `res/drawable/launch_background.xml` keeps `android:drawable="@android:color/white"`.
- `res/drawable-v21/launch_background.xml` keeps `android:drawable="?android:colorBackground"`.
- The image check resolves only an active `android:src="@drawable/launch_mark"`. The same text inside a comment fails.

`before`:

- `mobile.assets.launch_directory`: FAIL. `assets/launch_mark/` is not an entry under `flutter.assets`.
- `mobile.launch_xml.drawable.image_ref`: FAIL. `@drawable/launch_mark` is comment-only.
- `mobile.launch_xml.drawable_v21.image_ref`: FAIL. `@drawable/launch_mark` is comment-only.
- Both background criteria: PASS with the values above.

`after`:

- `mobile.assets.launch_directory`: PASS. `assets/launch_mark/` is registered.
- Both image-reference criteria: PASS through the active resource attribute.
- Both background criteria: PASS, unchanged from `before`.

## Runtime evidence

For both revisions the required runtime criterion is `mobile.tests.widget`.

- Declared dependency: `flutter_test` from the Flutter SDK.
- Generated package configuration: absent.
- Status: NOT_RUN.
- Reason: declared test dependency but no generated package configuration.
- Executed tests: 0.
- Required runtime check: not satisfied.

Zero executed tests never satisfy that check. NOT_RUN is not a test failure and is not success. A test failure is a separate imported result: executed count greater than 0 and at least one failing test.

## Expected report importer behavior

Accept a simulated CI report only when every key matches the revision being checked:

- `criterion`
- `candidate_sha`
- `environment`
- `verifier_version`
- `evidence_digest`

`candidate_sha` is the verifier's hash of that revision. `evidence_digest` covers the canonical report body excluding the digest field. The fixture does not embed either value.

Reject a stale or mismatched report when any key differs, including an old candidate SHA, another environment, another verifier version, or a digest that does not match the body. A model or chat claim is not a report. An empty success report, or any report with status success and zero executed tests, cannot mark the goal complete. Static PASS on `after` leaves the goal incomplete while runtime status is NOT_RUN.

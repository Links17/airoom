# Mobile launch fixture

Synthetic pair only. No image binaries, no generated package config, and no test output are included. The static checks run on `before` and `after`. XML comments are not active references. Both revisions declare `flutter_test` from the Flutter SDK and omit `.dart_tool/package_config.json`.

## Running the fixture checks

Run `python3 fixtures/mobile/test_fixture.py -v` from the repository root. Python 3 with PyYAML runs all three checks. Without PyYAML the YAML check is skipped. A skipped check leaves static verification incomplete. The test materializes a temporary PNG for both the Flutter asset and the Android drawable. It also removes the drawable to verify that the missing resource is detected. The two snapshots alone are inputs to a verifier and do not constitute a buildable Flutter application.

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

The trusted runner supplies a full Git commit ID and a separate lowercase SHA-256 digest over the exact JSON bytes, including whitespace. Do not include the digest or artifact reference in the report. A digest supplied by an untrusted report author cannot establish the origin of the evidence.

Run `cargo test -p airoom-core --lib db::goals::reports` and `cargo test -p airoom-core --test goals missing_flutter_config`. The Rust tests generate synthetic reports, exercise the importer, and reopen the database to check the persisted reason. One simulated report looks like this.

```json
{"schema_version":1,"criterion":0,"candidate_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","environment":"fixture","verifier_version":"sim-1","executed":0,"passed":0,"failed":0,"reason":"declared flutter_test but missing .dart_tool/package_config.json"}
```

Reject a stale or mismatched report when any key differs, including an old candidate SHA, another environment, another verifier version, or a digest that does not match the body. A model or chat claim is not a report. An empty success report, or any report with status success and zero executed tests, cannot mark the goal complete. Static PASS on `after` leaves the goal incomplete while runtime status is NOT_RUN.


## Optional real Flutter reproduction

Use a disposable directory with a Flutter SDK. Run `flutter create --no-pub --platforms=android launch_check` and enter `launch_check`. Keep the generated project manifest and widget test. Reproduce the asset declarations from each snapshot in turn, with a valid PNG in `assets/launch_mark/`. Copy the matching XML files under `android/app/src/main/res/` and add the PNG as `drawable/launch_mark.png` there.

On a fresh project confirm that `.dart_tool/package_config.json` is absent. Run `flutter test --no-pub --reporter json` and capture stdout, stderr and exit status separately. Record a preflight failure with no executed tests as NOT_RUN and preserve the actual reason. Run `flutter pub get` and repeat the test to obtain a separate runtime observation. Map actual executed counts and results into the report schema above. Never count suite loading as a passed widget test. The widget test alone cannot establish Android resource resolution or a successful launch.

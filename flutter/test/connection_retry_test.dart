import 'package:flutter_hbb/models/connection_retry.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('failures before usable video exhaust automatic retries', () {
    final retry = ConnectionRetry();
    // Each round may authenticate and show the Windows session chooser, but
    // must still consume the same budget if it disconnects before video.
    expect(List.generate(5, (_) => retry.nextDelay()!.inSeconds),
        [1, 2, 4, 8, 16]);
    expect(retry.nextDelay(), isNull);
    expect(retry.nextDelay(), isNull);
  });

  test('usable connection or explicit manual retry starts a fresh budget', () {
    final retry = ConnectionRetry();
    for (var n = 0; n < ConnectionRetry.maxAttempts; n++) {
      retry.nextDelay();
    }
    retry.reset();
    expect(retry.nextDelay(), const Duration(seconds: 1));
    expect(retry.nextDelay(), const Duration(seconds: 2));
  });
}

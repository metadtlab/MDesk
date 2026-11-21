import 'dart:math';

/// A Windows login lasts at most seven days; rotating access tokens must not
/// start another seven-day period. A shorter server deadline is authoritative.
class WindowsSessionLifetime {
  static const maximum = Duration(days: 7);

  static int deadline({
    required int nowMs,
    required int? serverRemainingSeconds,
    int? previousDeadlineMs,
    required bool newLogin,
  }) {
    var result = nowMs + maximum.inMilliseconds;
    if (!newLogin && previousDeadlineMs != null) {
      result = min(result, previousDeadlineMs);
    }
    if (serverRemainingSeconds != null) {
      result = min(result, nowMs + max(0, serverRemainingSeconds) * 1000);
    }
    return result;
  }

  static bool expired(int? deadlineMs, int nowMs) =>
      deadlineMs != null && nowMs >= deadlineMs;
}

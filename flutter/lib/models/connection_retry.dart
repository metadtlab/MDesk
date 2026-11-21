/// Automatic retries are consecutive until the connection actually becomes
/// usable. Authentication/PeerInfo alone must not restart the budget.
class ConnectionRetry {
  static const maxAttempts = 5;
  int _attempts = 0;

  Duration? nextDelay() {
    if (_attempts >= maxAttempts) return null;
    return Duration(seconds: 1 << _attempts++);
  }

  void reset() => _attempts = 0;
}

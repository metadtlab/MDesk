import 'dart:async';

/// Rechecks after startup/network failures, without overlapping manual checks.
class MDeskUpdateChecker {
  MDeskUpdateChecker({
    required this.check,
    required this.restoreSchedule,
    this.interval = const Duration(minutes: 15),
    this.timeout = const Duration(seconds: 30),
  });

  final Future<bool?> Function() check;
  final Future<void> Function() restoreSchedule;
  final Duration interval;
  final Duration timeout;
  Timer? _startupTimer;
  Timer? _periodicTimer;
  Future<bool?>? _inFlight;

  void start() {
    if (_periodicTimer != null) return;
    _startupTimer = Timer(const Duration(seconds: 3), checkNow);
    _periodicTimer = Timer.periodic(interval, (_) => checkNow());
  }

  Future<bool?> checkNow() => _inFlight ??= _run().whenComplete(() {
        _inFlight = null;
      });

  Future<bool?> _run() async {
    bool? result;
    try {
      result = await check().timeout(timeout);
    } catch (_) {
      // The next periodic/manual check must still be able to run.
    }
    if (result == null) {
      await restoreSchedule();
    }
    return result;
  }

  void dispose() {
    _startupTimer?.cancel();
    _periodicTimer?.cancel();
    _startupTimer = null;
    _periodicTimer = null;
  }
}

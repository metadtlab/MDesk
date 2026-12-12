import 'dart:async';

const mdeskLinuxPackageVersion =
    String.fromEnvironment('MDESK_LINUX_PACKAGE_VERSION');
const mdeskLinuxFilename = 'MDesk-linux-amd64.deb';
const mdeskLinuxDownloadUrl = 'https://787.kr/executables/$mdeskLinuxFilename';

// Compare the desktop build number and then the UTC suffix of a Linux rebuild.
// The publisher's 20-digit timestamp exceeds the range of a signed 64-bit int.
final _linuxVersion = RegExp(
    r'^(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?(?:\+linux\.(\d+))?$');

/// Returns the full package version for an update, an empty string when
/// current, or null when the server hasn't supplied valid Linux metadata.
String? mdeskLinuxUpdate(Object? data, String installed) {
  if (data is! Map || data['platform'] != 'linux' ||
      data['file_name'] != mdeskLinuxFilename) {
    return null;
  }
  final package = data['package_version'];
  if (package is! String || package.length > 80) return null;
  final candidate = _linuxVersion.firstMatch(package);
  final current = _linuxVersion.firstMatch(installed);
  if (candidate == null || current == null) return null;
  for (var i = 1; i <= candidate.groupCount; i++) {
    final next = BigInt.parse(candidate[i] ?? '0');
    final previous = BigInt.parse(current[i] ?? '0');
    if (next != previous) return next > previous ? package : '';
  }
  return '';
}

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

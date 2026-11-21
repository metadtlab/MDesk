/// Invalidates account-owned caches and asynchronous work on every transition.
/// The generation also rejects A -> logout -> A responses from the old login.
class AccountRequestScope {
  String _userName = '';
  String _userPkid = '';
  int _loginRevision = 0;
  int _generation = 0;

  int get generation => _generation;

  bool update(String userName, String userPkid, {int loginRevision = 0}) {
    if (_userName == userName &&
        _userPkid == userPkid &&
        _loginRevision == loginRevision) {
      return false;
    }
    _userName = userName;
    _userPkid = userPkid;
    _loginRevision = loginRevision;
    _generation++;
    return true;
  }

  bool accepts(int generation, String userName, String userPkid,
          {int loginRevision = 0}) =>
      userName.isNotEmpty &&
      generation == _generation &&
      userName == _userName &&
      userPkid == _userPkid &&
      loginRevision == _loginRevision;
}

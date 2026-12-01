"""Fixed executor program for python3-apt. Arguments are a literal name and pin (empty for removal)."""
import os
import sys
import subprocess

import apt
import apt_pkg


def transact(name, pin):
    os.environ["DEBIAN_FRONTEND"] = "noninteractive"
    if pin and subprocess.run(["/usr/bin/dpkg", "--validate-version", pin], check=False).returncode:
        return 24
    apt_pkg.init()
    apt_pkg.config.set("APT::Install-Recommends", "false")
    apt_pkg.config.set("APT::Install-Suggests", "false")
    # Keep the frontend lock while dpkg takes the inner lock during commit.
    with apt_pkg.SystemLock():
        cache = apt.Cache()
        if cache.broken_count or cache.dpkg_journal_dirty:
            return 22
        installed = []
        for raw in cache._cache.packages:
            if raw.current_state not in (apt_pkg.CURSTATE_INSTALLED, apt_pkg.CURSTATE_CONFIG_FILES,
                                         apt_pkg.CURSTATE_NOT_INSTALLED) or raw.inst_state != apt_pkg.INSTSTATE_OK:
                return 23
            if raw.name == name and raw.current_state == apt_pkg.CURSTATE_INSTALLED:
                if raw.selected_state not in (apt_pkg.SELSTATE_INSTALL, apt_pkg.SELSTATE_HOLD):
                    return 23
                installed.append(cache[raw.get_fullname()])
        if len({p.installed.version for p in installed}) > 1:
            return 23
        if (installed and installed[0].installed.version == pin) or (not installed and not pin):
            return 0
        if any(p._pkg.selected_state == apt_pkg.SELSTATE_HOLD for p in installed):
            return 20
        if name not in cache:
            return 21
        pkg = cache[name]
        if pkg._pkg.name != name or any(p.fullname != pkg.fullname for p in installed):
            return 23
        if pkg._pkg.selected_state == apt_pkg.SELSTATE_HOLD:
            return 20
        if pin:
            candidate = next((v for v in pkg.versions if v.version == pin and v.downloadable), None)
            if candidate is None:
                return 21
            # Dpkg can transfer files through Replaces without removing their previous package.
            for group in candidate.get_dependencies("Replaces"):
                for relation in group.or_dependencies:
                    if any(v.package.fullname != pkg.fullname for v in relation.installed_target_versions):
                        return 22
            pkg.candidate = candidate
            pkg.mark_install(auto_fix=False, auto_inst=True, from_user=not pkg.is_auto_installed)
        else:
            if pkg.essential or pkg.installed.record.get("Protected", "no") == "yes":
                return 22
            pkg.mark_delete(auto_fix=False, purge=False)
        # Inspect the exact in-memory transaction that commit will execute, under the same lock.
        if cache.broken_count or [p.fullname for p in cache.get_changes()] != [pkg.fullname]:
            return 22
        if pin and (pkg.marked_delete or pkg.candidate.version != pin):
            return 22
        if not pin and not pkg.marked_delete:
            return 22
        if not cache.commit(allow_unauthenticated=False):
            return 1
        return 10


sys.exit(transact(sys.argv[1], sys.argv[2]))

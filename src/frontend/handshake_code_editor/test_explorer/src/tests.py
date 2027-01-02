"""Finds and runs the tests of pytest or unittest, and tells about them in lines of JSON.

Gets one line on stdin: {"files": [..], "keys": [..] or null, "coverage": file or null}. Without keys it only finds them.
"""

import json
import os
import sys
import time
import traceback

request = json.loads(sys.stdin.buffer.readline())
project = os.getcwd()
# What tests write goes to stderr, so that only our lines are on stdout.
told = os.fdopen(os.dup(1), "w", encoding="utf-8")
os.dup2(2, 1)
# A test that reads the keyboard gets nothing, as with pytest.
nothing = os.open(os.devnull, os.O_RDONLY)
os.dup2(nothing, 0)


def tell(**event):
    told.write(json.dumps(event) + "\n")
    told.flush()


def spot(trace):
    """The deepest place in the project, not in a library."""
    for file, line in reversed(trace):
        file = os.path.join(project, file)
        if os.path.normcase(file).startswith(os.path.normcase(project) + os.sep) and "site-packages" not in file:
            return {"file": file, "line": line - 1}
    return None


class Coverage:
    def __enter__(self):
        self.coverage = None
        if request["coverage"]:
            try:
                import coverage
            except ImportError:
                sys.exit("coverage needs the package `coverage` in the Python of this project")
            self.coverage = coverage.Coverage(data_file=None, source=[project])
            self.coverage.start()

    def __exit__(self, *_):
        if self.coverage:
            self.coverage.stop()
            self.coverage.lcov_report(outfile=request["coverage"])


class ForPytest:
    def __init__(self):
        self.open = {}

    def key(self, nodeid, config):
        file, *rest = nodeid.split("::")
        root = str(getattr(config, "rootpath", None) or config.rootdir)
        return "::".join([os.path.normpath(os.path.join(root, file)), *rest])

    def pytest_configure(self, config):
        self.config = config

    def pytest_collectreport(self, report):
        if report.failed:
            tell(event="problem", text=str(report.longrepr))

    def pytest_collection_finish(self, session):
        if request["keys"] is not None:
            return
        for item in session.items:
            file, line = item.reportinfo()[:2]
            tell(event="test", key=self.key(item.nodeid, session.config), file=str(file), line=line)

    def pytest_runtest_logstart(self, nodeid, location):
        tell(event="start", key=self.key(nodeid, self.config))

    def pytest_runtest_logreport(self, report):
        test = self.open.setdefault(report.nodeid, {"outcome": "passed", "took": 0.0, "failures": [], "output": ""})
        test["took"] += report.duration
        if report.failed:
            test["outcome"] = "failed"
            crash = getattr(report.longrepr, "reprcrash", None)
            entries = getattr(getattr(report.longrepr, "reprtraceback", None), "reprentries", [])
            places = [getattr(entry, "reprfileloc", None) for entry in entries]
            trace = [(place.path, place.lineno) for place in places if place]
            text = crash.message if crash else str(report.longrepr or report.outcome)
            test["failures"].append({"text": text, "spot": spot(trace)})
            test["output"] += str(report.longrepr or "") + "\n"
        elif report.skipped and not hasattr(report, "wasxfail") and test["outcome"] == "passed":
            test["outcome"] = "skipped"
        if report.when == "teardown":
            test["output"] += "".join(text for name, text in report.sections if name.startswith("Captured"))
            tell(event="end", key=self.key(report.nodeid, self.config), **self.open.pop(report.nodeid))


def with_pytest(pytest):
    wanted = request["keys"]
    arguments = ["--collect-only", "-q"] if wanted is None else wanted
    # 1: tests failed. 5: there are none.
    code = pytest.main(arguments, plugins=[ForPytest()])
    return 0 if code in (0, 1, 5) or wanted is None and code == 2 else int(code)


def with_unittest():
    import importlib
    import unittest

    def tests(suite):
        for test in suite:
            if isinstance(test, unittest.TestSuite):
                yield from tests(test)
            else:
                yield test

    def key(file, test):
        return file + "::" + type(test).__qualname__.replace(".", "::") + "::" + test._testMethodName

    def failure(error):
        text = "".join(traceback.format_exception_only(*error[:2])).strip()
        trace = [(frame.filename, frame.lineno) for frame in traceback.extract_tb(error[2])]
        return {"text": text, "spot": spot(trace)}, "".join(traceback.format_exception(*error))

    class Result(unittest.TestResult):
        def startTest(self, test):
            super().startTest(test)
            self.test = {"outcome": "passed", "failures": [], "output": ""}
            self.started = time.perf_counter()
            tell(event="start", key=keys[test])

        def fail(self, test, error):
            if test not in keys:
                # The preparation of a class or module: none of its tests ran.
                tell(event="problem", text=failure(error)[1])
                return
            found, output = failure(error)
            self.test["outcome"] = "failed"
            self.test["failures"].append(found)
            self.test["output"] += output

        addError = addFailure = fail

        def addSubTest(self, test, subtest, error):
            if error:
                self.fail(test, error)
                self.test["failures"][-1]["text"] = str(subtest) + "\n" + self.test["failures"][-1]["text"]

        def addSkip(self, test, reason):
            if test in keys:
                self.test["outcome"] = "skipped"
                self.test["output"] += reason

        def addUnexpectedSuccess(self, test):
            self.test["outcome"] = "failed"
            self.test["failures"].append({"text": "it passed, but a failure was expected", "spot": None})

        def stopTest(self, test):
            written = [stream.getvalue() for stream in (self._stdout_buffer, self._stderr_buffer) if stream]
            self.test["output"] += "".join(written)
            tell(event="end", key=keys[test], took=time.perf_counter() - self.started, **self.test)
            self._mirrorOutput = False
            super().stopTest(test)

    keys, chosen = {}, unittest.TestSuite()
    for file in request["files"]:
        # The module has the name that the project itself uses: from the first folder that is no package.
        folder, parts = os.path.dirname(file), [os.path.splitext(os.path.basename(file))[0]]
        while os.path.isfile(os.path.join(folder, "__init__.py")):
            folder, name = os.path.split(folder)
            parts.insert(0, name)
        sys.path.insert(0, folder)
        try:
            # Two files with the same name in different folders are different modules.
            known = sys.modules.get(parts[0])
            if known and len(parts) == 1 and getattr(known, "__file__", None) != file:
                del sys.modules[parts[0]]
            module = importlib.import_module(".".join(parts))
            found = unittest.defaultTestLoader.loadTestsFromModule(module)
        except Exception:
            tell(event="problem", text=traceback.format_exc())
            continue
        for test in tests(found):
            keys[test] = key(file, test)
            method = getattr(type(test), test._testMethodName, None)
            code = getattr(getattr(method, "__wrapped__", method), "__code__", None)
            if request["keys"] is None:
                line = code and os.path.normcase(code.co_filename) == os.path.normcase(file) and code.co_firstlineno - 1
                tell(event="test", key=keys[test], file=file, line=line or 0)
        if request["keys"] is not None:
            wanted = set(request["keys"])
            chosen.addTests(test for test in tests(found) if keys[test] in wanted)
    if request["keys"] is not None:
        result = Result()
        result.buffer = True
        chosen.run(result)
    return 0


with Coverage():
    try:
        import pytest
    except ImportError:
        pytest = None
    code = with_pytest(pytest) if pytest else with_unittest()
sys.exit(code)

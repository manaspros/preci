@echo off
echo ci: running checks
if exist BROKEN (
  echo ci: FAIL check 'widget-test' ^(BROKEN marker present^) 1>&2
  exit /b 1
)
echo ci: all checks passed

食用方法：先在powershell（管理员权限）上执行：
netsh http add urlacl url=http://localhost:8080/ user="$env:USERDOMAIN\$env:USERNAME"
然后运行本体

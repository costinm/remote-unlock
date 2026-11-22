# Remote unlock for Wayland and console

This is a replacement for lock screens - but instead of using a password from /etc/shadow
via PAM or suid or other system mechisms, it is using a remote, trusted device (Android or
another laptop) for unlocking.

It does have an optional fallback to a local 'pin' - the goal is to focus on remote and
multi-factor authentication.

Traditional Unix has one trusted server shared by many 'users' that log in to consoles or via X11, and an 'admin' that manages the users.

Modern users have many personal devices - sometimes with 'profiles' but rarely shared
with other users - and not all are equally trust-worthy.

Avoiding passwords or secrets on most devices - or keeping them encrypted - is usually
safer and easier, unfortunately most screen lockers and console apps are using the old style passwd and PAM.

Nothing wrong with /etc/password and PAM - if you really have a server shared by many users.

Note that web servers, databases, etc have their own user management - and it is not using
shadow or PAM, users don't have access to the console and can't run shell or install/run any app they want.

## App isolation

Instead of multiple users, I think it is useful to use the same model as Android and docker
and separate each application with its own 'home' and UID - witout access to the user
real home and UID. That's a separate problem for now - may be added to this project as well.

## Login screen 

For now the focus is on the lock screen - but for a single user machine the lock screen
and the login screen are about the same, there is no need to enter a user name if there is only one.
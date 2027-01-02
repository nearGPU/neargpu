# Delta for control-plane

## ADDED Requirements

### Requirement: One Control Plane for Each Database Folder
A standalone Control Plane with a built-in database SHALL lock the database's folder before it opens the database, and until its process ends, however it ends. If another Control Plane has locked the folder, it SHALL end without opening the database, with a message that names the folder. If the folder cannot be locked for another reason, it SHALL warn and start.

#### Scenario: A second start on the same folder
- **WHEN** a Control Plane is started with the database folder of another one that is running, on the same or on another port
- **THEN** it SHALL end with a message that names the folder, and the accounts SHALL still be there after the first one has been restarted

#### Scenario: Two first starts at the same moment
- **WHEN** two Control Planes are started at the same moment with a folder that does not exist yet
- **THEN** one of them SHALL create the database, and the other one SHALL end with that message

#### Scenario: Two containers that share the folder
- **WHEN** a Control Plane is started in a container while another one has been running for some time in a second container, and the two share nothing but the database folder
- **THEN** it SHALL end with that message

#### Scenario: A start after a crash
- **WHEN** the Control Plane that used the folder was killed, and another one is started
- **THEN** it SHALL open the database without waiting, and without anyone having to remove a file

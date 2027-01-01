/*
 * postgrejs_gateway: an OAuth validator for PostgreSQL 18 and 19, for postgrejs-gateway's token
 * logins.
 *
 * The proxy presents a one-time ticket as the bearer token. This module asks the agent whether
 * the ticket is good, over the agent's validator socket, and lets the login in when it is. One
 * login is one question on a connection of its own: the ticket, the role and the database, each
 * ended by a zero byte. The agent answers with "ok" and the authn_id, or "no" and the reason,
 * each ended the same way, and hangs up.
 *
 * Design: docs/decisions/gateway.md, "Token logins on PostgreSQL 18".
 */
#include "postgres.h"

#include <errno.h>
#include <limits.h>
#include <fcntl.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include "fmgr.h"
#include "libpq/libpq-be.h"
#include "libpq/oauth.h"
#include "miscadmin.h"
#include "portability/instr_time.h"
#include "storage/latch.h"
#include "utils/guc.h"
#include "utils/wait_event.h"

PG_MODULE_MAGIC_EXT(.name = "postgrejs_gateway");

/* How long the agent has to answer, from the moment the module starts to connect. */
#define ANSWER_TIMEOUT_MS 2000

/* The longest answer the module reads: two words and an authn_id, with room to spare. */
#define MAX_ANSWER 1024

static char *agent_socket = NULL;

/* The user id postgrejs-agent runs as; -1 for the server's own. */
static int	agent_uid = -1;

static bool validate_ticket(const ValidatorModuleState *state, const char *token,
							const char *role, ValidatorModuleResult *result);

static const OAuthValidatorCallbacks callbacks = {
	.magic = PG_OAUTH_VALIDATOR_MAGIC,
	.validate_cb = validate_ticket,
};

void
_PG_init(void)
{
	DefineCustomStringVariable("postgrejs_gateway.agent_socket",
							   "The path of postgrejs-agent's validator socket.",
							   "The same path as [validator] socket in the agent's settings.",
							   &agent_socket,
							   "",
							   PGC_SIGHUP,
							   0,
							   NULL, NULL, NULL);
	DefineCustomIntVariable("postgrejs_gateway.agent_uid",
							"The user id postgrejs-agent runs as.",
							"Only a process of this user is believed at the socket. -1, the default, "
							"is the server's own user.",
							&agent_uid,
							-1, -1, INT_MAX,
							PGC_SIGHUP,
							0,
							NULL, NULL, NULL);
	MarkGUCPrefixReserved("postgrejs_gateway");
}

const OAuthValidatorCallbacks *
_PG_oauth_validator_module_init(void)
{
	return &callbacks;
}

/* Milliseconds left of ANSWER_TIMEOUT_MS since `start`, never below zero. */
static long
remaining_ms(instr_time start)
{
	instr_time	now;
	long		spent;

	INSTR_TIME_SET_CURRENT(now);
	INSTR_TIME_SUBTRACT(now, start);
	spent = (long) INSTR_TIME_GET_MILLISEC(now);
	return spent >= ANSWER_TIMEOUT_MS ? 0 : ANSWER_TIMEOUT_MS - spent;
}

/*
 * Waits until `fd` is ready for `event`, still answering the backend's interrupts. Returns false
 * when the time is up.
 */
static bool
wait_for(int fd, int event, instr_time start)
{
	for (;;)
	{
		long		left = remaining_ms(start);
		int			rc;

		if (left == 0)
			return false;
		rc = WaitLatchOrSocket(MyLatch,
							   WL_LATCH_SET | event | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH,
							   fd, left, PG_WAIT_EXTENSION);
		if (rc & WL_LATCH_SET)
		{
			ResetLatch(MyLatch);
			CHECK_FOR_INTERRUPTS();
		}
		if (rc & event)
			return true;
	}
}

/*
 * Sends the question and reads the answer into `answer`, which holds `size` bytes. Returns the
 * number of bytes read, or -1 after logging why the agent could not be asked.
 */
static ssize_t
ask_agent(const char *question, size_t question_len, char *answer, size_t size)
{
	struct sockaddr_un addr;
	instr_time	start;
	size_t		sent = 0;
	size_t		got = 0;
	int			fd;

	if (agent_socket == NULL || agent_socket[0] == '\0')
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("postgrejs_gateway.agent_socket is not set")));
		return -1;
	}
	if (strlen(agent_socket) >= sizeof(addr.sun_path))
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("postgrejs_gateway.agent_socket is too long for a Unix socket path: \"%s\"",
						agent_socket)));
		return -1;
	}

	INSTR_TIME_SET_CURRENT(start);
	fd = socket(AF_UNIX, SOCK_STREAM, 0);
	if (fd < 0)
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("could not create a socket for postgrejs-agent: %m")));
		return -1;
	}
	if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0)
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("could not make the socket for postgrejs-agent non-blocking: %m")));
		close(fd);
		return -1;
	}

	memset(&addr, 0, sizeof(addr));
	addr.sun_family = AF_UNIX;
	strlcpy(addr.sun_path, agent_socket, sizeof(addr.sun_path));
	/* A Unix socket connects at once or not at all; a full backlog counts as an agent that is
	 * not answering. */
	if (connect(fd, (struct sockaddr *) &addr, sizeof(addr)) < 0)
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("could not connect to postgrejs-agent at \"%s\": %m", agent_socket)));
		close(fd);
		return -1;
	}

	/*
	 * Whoever can bind the path could answer "ok" for any ticket, and with delegate_ident_mapping
	 * that is a login as any role: a local user, while the agent is stopped and its socket sits in
	 * a directory others can write to. So the answer counts only from a process of the agent's
	 * user, as the agent in turn answers only the server's.
	 */
	{
		uid_t		expected = agent_uid >= 0 ? (uid_t) agent_uid : geteuid();
		uid_t		peer_uid;
		gid_t		peer_gid;

		if (getpeereid(fd, &peer_uid, &peer_gid) < 0)
		{
			ereport(LOG_SERVER_ONLY,
					(errmsg("could not tell which user listens at \"%s\": %m", agent_socket)));
			close(fd);
			return -1;
		}
		if (peer_uid != expected)
		{
			ereport(LOG_SERVER_ONLY,
					(errmsg("refused the answer at \"%s\": its process runs as user %u, and postgrejs-agent as user %u",
							agent_socket, (unsigned) peer_uid, (unsigned) expected),
					 errhint("Set postgrejs_gateway.agent_uid to the user id postgrejs-agent runs as.")));
			close(fd);
			return -1;
		}
	}

	while (sent < question_len)
	{
		ssize_t		n = send(fd, question + sent, question_len - sent, 0);

		if (n > 0)
			sent += n;
		else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR))
		{
			if (!wait_for(fd, WL_SOCKET_WRITEABLE, start))
				goto timed_out;
		}
		else
		{
			ereport(LOG_SERVER_ONLY,
					(errmsg("could not send the question to postgrejs-agent: %m")));
			close(fd);
			return -1;
		}
	}

	for (;;)
	{
		ssize_t		n = recv(fd, answer + got, size - got, 0);

		if (n > 0)
		{
			got += n;
			if (got == size)
				break;
		}
		else if (n == 0)
			break;
		else if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)
		{
			if (!wait_for(fd, WL_SOCKET_READABLE, start))
				goto timed_out;
		}
		else
		{
			ereport(LOG_SERVER_ONLY,
					(errmsg("could not read the answer of postgrejs-agent: %m")));
			close(fd);
			return -1;
		}
	}
	close(fd);
	return (ssize_t) got;

timed_out:
	ereport(LOG_SERVER_ONLY,
			(errmsg("postgrejs-agent did not answer within %d ms", ANSWER_TIMEOUT_MS)));
	close(fd);
	return -1;
}

static bool
validate_ticket(const ValidatorModuleState *state, const char *token,
				const char *role, ValidatorModuleResult *result)
{
	const char *database = MyProcPort != NULL ? MyProcPort->database_name : NULL;
	StringInfoData question;
	char		answer[MAX_ANSWER];
	ssize_t		got;
	const char *word;
	const char *detail;
	size_t		word_len;

	result->authorized = false;
	if (database == NULL)
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("postgrejs_gateway found no database name for the login")));
		return false;
	}

	initStringInfo(&question);
	appendBinaryStringInfo(&question, token, strlen(token) + 1);
	appendBinaryStringInfo(&question, role, strlen(role) + 1);
	appendBinaryStringInfo(&question, database, strlen(database) + 1);

	got = ask_agent(question.data, question.len, answer, sizeof(answer));
	pfree(question.data);
	if (got < 0)
		return false;

	/* Two fields, each ended by a zero byte. */
	word = answer;
	word_len = strnlen(word, got);
	if (word_len == (size_t) got)
		goto malformed;
	detail = word + word_len + 1;
	if (strnlen(detail, got - word_len - 1) == (size_t) (got - word_len - 1))
		goto malformed;

	if (strcmp(word, "ok") == 0)
	{
		result->authorized = true;
		result->authn_id = pstrdup(detail);
		return true;
	}
	if (strcmp(word, "no") == 0)
	{
		ereport(LOG_SERVER_ONLY,
				(errmsg("postgrejs-agent refused the ticket for role \"%s\" and database \"%s\": %s",
						role, database, detail)));
		return true;
	}

malformed:
	ereport(LOG_SERVER_ONLY,
			(errmsg("postgrejs-agent sent an answer the module does not understand")));
	return false;
}

*** Settings ***
Library    Collections
Library    OperatingSystem
Library    String
Library    importlib

*** Keywords ***
Event Adapter
    [Arguments]    ${type_name}
    ${types}=    Import Module    openai.types.realtime
    ${type}=    Call Method    ${types}    __getattribute__    ${type_name}
    ${pydantic}=    Import Module    pydantic
    ${adapter}=    Call Method    ${pydantic}    TypeAdapter    ${type}
    RETURN    ${adapter}

Validate OpenAI Event
    [Arguments]    ${adapter}    ${event}
    Call Method    ${adapter}    validate_python    ${event}    strict=${True}    extra=forbid

Read Transcript
    [Arguments]    ${path}
    ${json}=    Import Module    json
    ${text}=    Get File    ${path}
    @{lines}=    Split To Lines    ${text}
    @{frames}=    Create List
    VAR    ${previous}    ${0}
    FOR    ${line}    IN    @{lines}
        ${row}=    Call Method    ${json}    loads    ${line}
        Should Be True    type($row["t_ms"]) is int and $row["t_ms"] >= $previous
        VAR    ${previous}    ${row}[t_ms]
        IF    $row["dir"] == "meta"
            Should Be String    ${row}[note]
        ELSE
            Should Be True    $row["dir"] in ("client", "server") and isinstance($row["event"], dict)
            Append To List    ${frames}    ${row}
        END
    END
    Should Not Be Empty    ${frames}    Empty transcript: ${path}
    RETURN    ${frames}

Validate Bridge Transcript
    [Arguments]    ${file}    ${pair}    ${client}    ${server}
    ${frames}=    Read Transcript    ${file}
    FOR    ${index}    ${frame}    IN ENUMERATE    @{frames}
        TRY
            IF    $frame["dir"] == "client"
                Should Not Be Equal    ${pair}    openai-gemini
                Validate OpenAI Event    ${client}    ${frame}[event]
            ELSE
                Should Be True    $pair in ("openai-gemini", "openai-openai")
                Validate OpenAI Event    ${server}    ${frame}[event]
            END
        EXCEPT    AS    ${why}
            Fail    ${file} frame ${index}: ${why}
        END
    END

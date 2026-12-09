module multi_clock_bus (
    input  logic        cfg_clk,
    input  logic        cfg_rst_n,
    input  logic        cfg_mode_wr,
    input  logic [1:0]  cfg_mode_in,
    input  logic        cfg_cmd_wr,
    input  logic [15:0] cfg_cmd_in,
    output logic        cfg_busy,

    input  logic        core_clk,
    input  logic        core_rst_n,
    output logic [15:0] core_result,
    output logic        core_valid
);
    logic [1:0]  cfg_mode_q;
    logic [15:0] cfg_cmd_q;
    logic        cmd_req_q, ack_s1, ack_s2;
    logic        req_s1, req_s2, cmd_ack_q;

    assign cfg_busy = cmd_req_q ^ ack_s2;

    always_ff @(posedge cfg_clk or negedge cfg_rst_n) begin
        if (!cfg_rst_n) begin
            cfg_mode_q <= 2'd0;
            cfg_cmd_q  <= 16'd0;
            cmd_req_q  <= 1'b0;
            ack_s1     <= 1'b0;
            ack_s2     <= 1'b0;
        end else begin
            ack_s1 <= cmd_ack_q;
            ack_s2 <= ack_s1;
            if (cfg_mode_wr) begin
                cfg_mode_q <= cfg_mode_in;
            end
            if (cfg_cmd_wr && !cfg_busy) begin
                cfg_cmd_q <= cfg_cmd_in;
                cmd_req_q <= ~cmd_req_q;
            end
        end
    end

    wire cmd_pulse = req_s2 ^ cmd_ack_q;

    logic [15:0] core_cmd_q;

    always_ff @(posedge core_clk or negedge core_rst_n) begin
        if (!core_rst_n) begin
            req_s1      <= 1'b0;
            req_s2      <= 1'b0;
            cmd_ack_q   <= 1'b0;
            core_cmd_q  <= 16'd0;
            core_result <= 16'd0;
            core_valid  <= 1'b0;
        end else begin
            req_s1     <= cmd_req_q;
            req_s2     <= req_s1;
            cmd_ack_q  <= req_s2;
            core_valid <= cmd_pulse;
            if (cmd_pulse) begin
                core_cmd_q <= cfg_cmd_q;
            end
            // Quasi-static mode register sampled continuously in core_clk
            core_result <= core_cmd_q ^ {14'd0, cfg_mode_q};
        end
    end
endmodule

module b_sem_handshake_data_change (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_n,
    input  logic        send_a,
    input  logic [15:0] data_in,
    output logic [15:0] data_out,
    output logic        valid_out
);
    logic        req_a, ack_s1, ack_s2;
    logic [15:0] data_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            req_a <= 1'b0; data_a <= 16'd0; ack_s1 <= 1'b0; ack_s2 <= 1'b0;
        end else begin
            ack_s1 <= ack_b;
            ack_s2 <= ack_s1;
            // BUG: data_a changes every cycle instead of holding until ack_s2 returns
            data_a <= data_in;
            if (!req_a && !ack_s2 && send_a) req_a <= 1'b1;
            else if (req_a && ack_s2)        req_a <= 1'b0;
        end
    end

    logic req_s1, req_s2, ack_b;
    wire cap_en = req_s2 & ~ack_b;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            req_s1 <= 1'b0; req_s2 <= 1'b0; ack_b <= 1'b0;
            data_out <= 16'd0; valid_out <= 1'b0;
        end else begin
            req_s1    <= req_a;
            req_s2    <= req_s1;
            ack_b     <= req_s2;
            valid_out <= cap_en;
            if (cap_en) data_out <= data_a;
        end
    end
endmodule
